//! Windows 桌面壳的「软件内更新」。
//!
//! 分工：检查与下载复用 sidecar `bin\tc.exe update ...`（Rust 核心只有一份实现），
//! 桌面壳只负责界面、进度转发、静默安装和重启。这样 CLI、安卓、桌面看到的是同一套
//! 版本判断与校验逻辑，不会各写一份然后漂移。
//!
//! 安装流程（NSIS）：
//!   1) 下载并校验好的 `*setup.exe` 落在 `%APPDATA%\com.tongchuan.desktop\updates\`；
//!   2) 用 PowerShell `-EncodedCommand` 起一个一次性脚本：等本进程退出 → `/S` 跑安装包 →
//!      重新拉起本程序。用 EncodedCommand 是为了绕开中文路径与 cmd 的 OEM 代码页问题；
//!   3) 主动退出桌面壳；Job Object 会连带结束 daemon，安装器的 PREINSTALL 也会 taskkill 兜底。

use std::io::{BufRead, BufReader, Read};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DETACHED_PROCESS: u32 = 0x0000_0008;
/// 种子检查结果复用 60 秒：启动静默检查与打开窗口时的检查共用一次网络请求。
const CACHE_TTL: Duration = Duration::from_secs(60);

#[derive(Default)]
pub struct UpdateState {
    cache: Mutex<Option<(Instant, Value)>>,
    /// 正在下载的 tc.exe 进程号，供「取消」使用
    download_pid: Mutex<Option<u32>>,
}

fn data_dir(app: &AppHandle) -> Result<PathBuf, String> {
    app.path().app_data_dir().map_err(|e| e.to_string())
}

fn dismissed_file(app: &AppHandle) -> Option<PathBuf> {
    data_dir(app).ok().map(|d| d.join("update-dismissed.txt"))
}

fn dismissed_version(app: &AppHandle) -> Option<String> {
    let p = dismissed_file(app)?;
    std::fs::read_to_string(p)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn remember_dismissed(app: &AppHandle, version: &str) {
    if let Some(p) = dismissed_file(app) {
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(p, version);
    }
}

/// 当前是不是安装版（在 `%LOCALAPPDATA%\通传` 下）。
/// 绿色版（免安装 exe）不自动安装：没有卸载注册项，静默装到用户目录会让用户莫名其妙。
fn is_installed() -> bool {
    let Some(exe) = std::env::current_exe().ok() else {
        return false;
    };
    let local = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_default();
    if local.as_os_str().is_empty() {
        return false;
    }
    exe.starts_with(local.join("通传"))
}

/// 跑一次 `tc update check --json`，返回最后一条 `UPDATE_CHECK` 事件。
fn check_sync() -> Result<Value, String> {
    let tc = crate::companion_tc();
    if !tc.exists() {
        return Err(format!("找不到内置的 tc.exe：{}", tc.display()));
    }
    let out = Command::new(&tc)
        .args(["update", "check", "--json"])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("调用 tc.exe 失败：{e}"))?;
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if msg.is_empty() {
            format!("检查更新失败（tc.exe 退出码 {:?}）", out.status.code())
        } else {
            msg
        });
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut last = None;
    for line in text.lines() {
        if let Ok(v) = serde_json::from_str::<Value>(line) {
            if v.get("kind").and_then(|k| k.as_str()) == Some("UPDATE_CHECK") {
                last = Some(v);
            }
        }
    }
    last.ok_or_else(|| "tc.exe 没有返回更新检查结果".to_string())
}

fn enrich(mut v: Value) -> Value {
    let installed = is_installed();
    if let Some(obj) = v.as_object_mut() {
        obj.insert("installed".into(), json!(installed));
        // 免安装版只能手动下载，界面据此隐藏「立即更新」
        if !installed {
            obj.insert("portable".into(), json!(true));
        }
    }
    v
}

/// 带 60 秒缓存的检查；`force` 时忽略缓存。
pub fn check_cached(app: &AppHandle, force: bool) -> Result<Value, String> {
    let state = app.state::<UpdateState>();
    if !force {
        if let Some((at, v)) = state.cache.lock().unwrap().as_ref() {
            if at.elapsed() < CACHE_TTL {
                return Ok(v.clone());
            }
        }
    }
    let v = enrich(check_sync()?);
    *state.cache.lock().unwrap() = Some((Instant::now(), v.clone()));
    Ok(v)
}

#[tauri::command]
pub async fn update_check(app: AppHandle, force: Option<bool>) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || check_cached(&app, force.unwrap_or(false)))
        .await
        .map_err(|e| format!("检查更新线程失败：{e}"))?
}

/// 起后台下载；进度通过 `update-progress` 事件推给窗口，完成发 `update-ready`。
#[tauri::command]
pub fn update_start(app: AppHandle) -> Result<(), String> {
    let data = data_dir(&app)?;
    let dest = data.join("updates");
    let handle = app.clone();
    std::thread::spawn(move || match download_sync(&handle, &dest) {
        Ok(path) => {
            let _ = handle.emit("update-ready", json!({ "path": path }));
        }
        Err(e) => {
            let _ = handle.emit("update-error", json!({ "message": e }));
        }
    });
    Ok(())
}

fn download_sync(app: &AppHandle, dest: &Path) -> Result<String, String> {
    std::fs::create_dir_all(dest).map_err(|e| format!("建下载目录失败：{e}"))?;
    let tc = crate::companion_tc();
    let mut child = Command::new(&tc)
        .args([
            "update",
            "download",
            "--dest",
            &dest.display().to_string(),
            "--json",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("启动下载失败：{e}"))?;
    {
        let state = app.state::<UpdateState>();
        *state.download_pid.lock().unwrap() = Some(child.id());
    }
    // stderr 单独线程收：边读 stdout 边等，避免管道写满把子进程卡死
    let mut stderr = child.stderr.take();
    let err_thread = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(mut e) = stderr.take() {
            let _ = e.read_to_string(&mut s);
        }
        s
    });

    let mut installer: Option<String> = None;
    if let Some(stdout) = child.stdout.take() {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            match v.get("kind").and_then(|k| k.as_str()) {
                Some("UPDATE_PROGRESS") => {
                    let _ = app.emit(
                        "update-progress",
                        json!({
                            "pct": v.get("pct").and_then(|x| x.as_u64()).unwrap_or(0),
                            "bytes": v.get("bytes").and_then(|x| x.as_u64()).unwrap_or(0),
                            "total": v.get("total").and_then(|x| x.as_u64()).unwrap_or(0),
                        }),
                    );
                }
                Some("UPDATE_DOWNLOADED") => {
                    installer = v
                        .get("path")
                        .and_then(|p| p.as_str())
                        .map(|s| s.to_string());
                }
                _ => {}
            }
        }
    }
    let status = child.wait().map_err(|e| format!("等待下载结束失败：{e}"))?;
    {
        let state = app.state::<UpdateState>();
        *state.download_pid.lock().unwrap() = None;
    }
    if !status.success() {
        let err = err_thread.join().unwrap_or_default();
        let err = err.trim();
        return Err(if err.is_empty() {
            "下载失败（tc.exe 非 0 退出）".to_string()
        } else {
            err.to_string()
        });
    }
    installer.ok_or_else(|| "下载结束但没有拿到安装包路径".to_string())
}

#[tauri::command]
pub fn update_cancel(app: AppHandle) {
    let state = app.state::<UpdateState>();
    let pid = *state.download_pid.lock().unwrap();
    if let Some(pid) = pid {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/F", "/T"])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
}

#[tauri::command]
pub fn update_hide(app: AppHandle) {
    if let Some(w) = app.get_webview_window("update") {
        let _ = w.hide();
    }
}

#[tauri::command]
pub fn update_later(app: AppHandle, version: String) {
    if !version.is_empty() {
        remember_dismissed(&app, &version);
    }
    update_hide(app);
}

#[tauri::command]
pub fn update_open(app: AppHandle, url: String) {
    // 只允许 http(s)，避免被页面传个 file:// 或别的协议进来
    let lower = url.to_ascii_lowercase();
    if !(lower.starts_with("https://") || lower.starts_with("http://")) {
        let _ = app.emit(
            "update-error",
            json!({ "message": "链接不合法，已取消打开" }),
        );
        return;
    }
    // `cmd /C start` 是 Windows 上最稳的「用默认浏览器打开」；URL 整体加引号，
    // 避免 123 网盘/发布页链接里的 `&` 被 cmd 当命令分隔符。
    let _ = Command::new("cmd")
        .args(["/C", "start", "", &url])
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}

#[tauri::command]
pub fn update_install(app: AppHandle, installer: String) -> Result<(), String> {
    let path = PathBuf::from(&installer);
    if !path.exists() {
        return Err("安装包不见了，请重新下载".to_string());
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !name.ends_with("setup.exe") {
        return Err("这不是通传的 Windows 安装包，已拒绝执行".to_string());
    }
    if !is_installed() {
        return Err("当前是免安装版，请到发布页手动下载新版；自动升级只支持安装版".to_string());
    }
    let exe = std::env::current_exe().map_err(|e| format!("取当前程序路径失败：{e}"))?;
    let pid = std::process::id();
    let script = format!(
        "$ErrorActionPreference='Stop'\n\
         Wait-Process -Id {pid} -ErrorAction SilentlyContinue\n\
         Start-Process -FilePath '{}' -ArgumentList '/S' -Wait\n\
         Start-Process -FilePath '{}'\n",
        ps_quote(&path.display().to_string()),
        ps_quote(&exe.display().to_string())
    );
    let encoded = base64_utf16le(&script);
    Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-EncodedCommand",
            &encoded,
        ])
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("启动安装脚本失败：{e}"))?;

    // 停掉 daemon（安装器也会再 taskkill 一次兜底），然后退出壳；脚本会等本进程退完再装
    crate::stop_daemon(&app.state::<crate::Daemon>());
    app.exit(0);
    Ok(())
}

fn ps_quote(s: &str) -> String {
    s.replace('\'', "''")
}

fn base64_utf16le(s: &str) -> String {
    let bytes: Vec<u8> = s
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect();
    const TABLE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

pub fn show_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("update") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

/// 启动后静默检查：有新版本且用户没对同一版本点过「稍后」，就把更新窗口亮出来。
pub fn startup_check(app: AppHandle) {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(6));
        let Ok(v) = check_cached(&app, false) else {
            return; // 静默检查失败不打扰用户，手动检查时才展示错误
        };
        if !v.get("available").and_then(|b| b.as_bool()).unwrap_or(false) {
            return;
        }
        let latest = v.get("latest").and_then(|s| s.as_str()).unwrap_or("");
        if latest.is_empty() || dismissed_version(&app).as_deref() == Some(latest) {
            return;
        }
        show_window(&app);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_encodes_utf16le_like_powershell_expects() {
        // "A" -> UTF-16LE 41 00 -> QQ== (matches .NET's Unicode encoding + ToBase64String)
        assert_eq!(base64_utf16le("A"), "QQA=");
        assert_eq!(base64_utf16le(""), "");
    }

    #[test]
    fn ps_quote_doubles_single_quotes() {
        assert_eq!(ps_quote("C:\\it's"), "C:\\it''s");
    }
}
