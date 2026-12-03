#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! 通传 Windows 桌面壳（v1.4.2，Tauri 2）
//!
//! 形态：一个正经的 Windows 应用 —— 原生托盘 + 管理页窗口，后台拉起 `tc.exe daemon`。
//! 关窗只是隐藏到托盘，托盘菜单可「打开管理页 / 重启接收 / 退出」。
//! v1.4.1 新增：只允许一个实例；收到文件时右下角浮出提示（点一下打开落点目录）；
//! 支持把文件/文件夹拖进窗口排队发送；修托盘右键菜单一闪就没。
//! v1.4.2 新增：右键菜单由桌面端自己维护（按发现到的设备重写注册表，带应用图标），
//! 命令行 `--send-to` 承接右键调用（GUI 子系统，不会闪黑窗）；管理页支持回车登录。
//! v1.7.0 新增：托盘「检查更新…」+ 独立更新窗口（下载、校验、静默安装并重启）。

mod update;

use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

// Job Object 绑定用最原始的 kernel32 FFI，避免额外依赖与 windows-sys 版本差异。
// 结构体布局按 Win32 头文件手写；若布局不对，SetInformationJobObject 会返回失败，
// attach 直接放弃（退化为旧行为，不会更糟），不影响 daemon 正常启动。
#[repr(C)]
#[derive(Default)]
struct JobBasicLimit {
    per_process_user_time_limit: i64,
    per_job_user_time_limit: i64,
    limit_flags: u32,
    minimum_working_set_size: usize,
    maximum_working_set_size: usize,
    active_process_limit: u32,
    affinity: usize,
    priority_class: u32,
    scheduling_class: u32,
}
#[repr(C)]
#[derive(Default)]
struct IoCounters {
    read_operation_count: u64,
    write_operation_count: u64,
    other_operation_count: u64,
    read_transfer_count: u64,
    write_transfer_count: u64,
    other_transfer_count: u64,
}
#[repr(C)]
#[derive(Default)]
struct JobExtendedLimit {
    basic: JobBasicLimit,
    io_info: IoCounters,
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;
const PROCESS_SET_QUOTA: u32 = 0x0100;
const PROCESS_TERMINATE: u32 = 0x0001;

#[link(name = "kernel32")]
extern "system" {
    fn CreateJobObjectW(attrs: *const c_void, name: *const u16) -> *mut c_void;
    fn SetInformationJobObject(job: *mut c_void, class: i32, info: *const c_void, len: u32) -> i32;
    fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
    fn CloseHandle(obj: *mut c_void) -> i32;
}

/// 把子进程绑到一个 Job Object，并设「job 句柄一关就杀掉其中所有进程」。
/// 这样不管桌面壳是正常退出、被任务管理器结束、还是崩溃，系统都会连带结束 tc.exe daemon，
/// 不会留下孤儿进程占着 28718/28719 让下次启动抢不到端口（返回 job 句柄，0 表示失败）。
fn attach_kill_on_close_job(pid: u32) -> isize {
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return 0;
        }
        let info = JobExtendedLimit {
            basic: JobBasicLimit {
                limit_flags: JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                ..Default::default()
            },
            ..Default::default()
        };
        let ok = SetInformationJobObject(
            job,
            JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
            &info as *const _ as *const c_void,
            std::mem::size_of::<JobExtendedLimit>() as u32,
        );
        if ok == 0 {
            CloseHandle(job);
            return 0;
        }
        let hp = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
        if hp.is_null() {
            CloseHandle(job);
            return 0;
        }
        let assigned = AssignProcessToJobObject(job, hp);
        CloseHandle(hp);
        if assigned == 0 {
            CloseHandle(job);
            return 0;
        }
        job as isize
    }
}

fn close_job(job: isize) {
    if job != 0 {
        unsafe {
            CloseHandle(job as *mut c_void);
        }
    }
}

#[link(name = "user32")]
extern "system" {
    fn MessageBoxW(hwnd: *mut c_void, text: *const u16, caption: *const u16, utype: u32) -> i32;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 右键发送失败时给一句人话；成功就静默退出（免得每次右键都弹框）。
fn message_box(text: &str, title: &str, icon: u32) {
    let t = wide(&text.replace('\n', "\r\n"));
    let c = wide(title);
    unsafe {
        MessageBoxW(std::ptr::null_mut(), t.as_ptr(), c.as_ptr(), icon);
    }
}

fn data_dir() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(|p| PathBuf::from(p).join("com.tongchuan.desktop"))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 桌面端旁边的 `bin\tc.exe`：安装目录、绿色版目录都是这个相对位置。
fn companion_tc() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|p| p.join("bin").join("tc.exe")))
        .unwrap_or_else(|| PathBuf::from("bin").join("tc.exe"))
}

fn reg(args: &[&str]) -> bool {
    Command::new("reg.exe")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn menu_debug(msg: &str) {
    let path = data_dir().join("menu.log");
    // 大小上限：分析用日志不必留全程，超过 1MB 截断重写，避免长期无限增长
    if let Ok(m) = std::fs::metadata(&path) {
        if m.len() > 1_048_576 {
            let _ = std::fs::write(&path, b"");
        }
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{}", msg);
    }
}

fn reg_add(key: &str, name: Option<&str>, value: &str) {
    let ok = match name {
        Some(n) => reg(&["add", key, "/v", n, "/d", value, "/f"]),
        None => reg(&["add", key, "/ve", "/d", value, "/f"]),
    };
    if !ok {
        menu_debug(&format!("reg_add FAIL {key} {:?}", name));
    }
}

fn reg_del(key: &str) {
    reg(&["delete", key, "/f"]);
}

struct Peer {
    addr: String,
    fp: String,
    name: String,
}

/// 同网段在线的设备。右键菜单要的是「能用的目标」，所以只取这次真的应答了的。
fn own_fingerprint() -> Option<String> {
    let out = Command::new(companion_tc())
        .arg("identity")
        .arg("--dir")
        .arg(data_dir().join("identity"))
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.split_whitespace()
        .find_map(|kv| kv.strip_prefix("fingerprint=").map(|s| s.to_string()))
}

fn discover_peers() -> Vec<Peer> {
    let out = match Command::new(companion_tc())
        .args(["discover", "--timeout", "3"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        Ok(o) => o,
        Err(_) => return Vec::new(),
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let own = own_fingerprint();
    let mut peers: Vec<Peer> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if !line.starts_with("PEER ") {
            continue;
        }
        let mut addr = String::new();
        let mut fp = String::new();
        let mut name = String::new();
        for kv in line.split_whitespace() {
            if let Some((k, v)) = kv.split_once('=') {
                match k {
                    "addr" => addr = v.to_string(),
                    "fp" => fp = v.to_string(),
                    "name" => name = v.to_string(),
                    _ => {}
                }
            }
        }
        // 回环是本机自己（桌面端和 daemon 在同一台机器），放菜单上没意义；
        // 指纹跟本机一样的也是自己（Radmin 之类的虚拟网卡会把它换个 IP 再报一遍）。
        if addr.is_empty() || fp.is_empty() || addr.starts_with("127.") {
            continue;
        }
        if own.as_deref() == Some(fp.as_str()) {
            continue;
        }
        if let Some(same) = peers.iter_mut().find(|p| p.fp == fp) {
            // 同一台设备报了两个地址时留局域网那个（192.168.*），VPN 地址只当兜底
            if !same.addr.starts_with("192.168.") && addr.starts_with("192.168.") {
                same.addr = addr;
            }
            continue;
        }
        peers.push(Peer {
            addr,
            name: if name.is_empty() {
                "未知设备".to_string()
            } else {
                name
            },
            fp,
        });
    }
    // 局域网地址排前面（VPN 虚拟网卡那种 26.x 地址排后面），最多放 3 个，菜单不至于太长
    peers.sort_by_key(|p| if p.addr.starts_with("192.168.") { 0 } else { 1 });
    peers.truncate(3);
    peers
}

/// 单次发现的窗口只有几秒，手机和 NAS 的公告周期不一样，一轮经常只逮到一个。
/// 这里合并多轮结果：同一指纹只留一条，地址优先局域网 192.168.*。
fn merge_peers(dst: &mut Vec<Peer>, src: Vec<Peer>) {
    for p in src {
        if let Some(same) = dst.iter_mut().find(|q| q.fp == p.fp) {
            if !same.addr.starts_with("192.168.") && p.addr.starts_with("192.168.") {
                same.addr = p.addr;
            }
            continue;
        }
        dst.push(p);
    }
    dst.sort_by_key(|p| if p.addr.starts_with("192.168.") { 0 } else { 1 });
    dst.truncate(3);
}

/// 重写右键菜单：`*\shell`（文件）、`Directory\shell`（文件夹）、`Folder\shell`。
/// 只认这三处的扁平项，不再用级联子菜单——级联要 SubCommands + 动态 shell 键，
/// Explorer 缓存一乱就变成空白项（v1.4.1 之前那套就是这么坏的）。
fn install_shell_menu() {
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(_) => return,
    };
    let ico = exe
        .parent()
        .map(|p| p.join("tongchuan.ico"))
        .filter(|p| p.exists());
    // 没有独立 ico 就用外壳自己的图标（exe 里嵌了同一枚），菜单项前面照样是通传的图标
    let icon_value = match &ico {
        Some(p) => p.display().to_string(),
        None => format!("{},0", exe.display()),
    };
    let roots = [
        "HKCU\\Software\\Classes\\*\\shell",
        "HKCU\\Software\\Classes\\Directory\\shell",
        "HKCU\\Software\\Classes\\Folder\\shell",
    ];

    // 旧版留下的入口全部清掉：级联项永远显示「（未发现设备）」，
    // 两个按设备写死的项指向根本不存在的 scripts\send-hidden.vbs 和错位的 tc.exe。
    for legacy in [
        "TongchuanSend",
        "TongchuanSendNAS",
        "TongchuanSendPhone",
        "TongchuanResendLast",
    ] {
        for r in roots {
            reg_del(&format!("{r}\\{legacy}"));
        }
    }

    // 发现设备走 UDP 公告，偶发丢包很常见。空结果绝不清空已有菜单：
    // 宁可用上一次的可用条目，也不要让右键菜单突然消失（用户会以为功能坏了）。
    let mut peers = discover_peers();
    // 设备和手机公告周期不同、还会被对端限速，单轮只回一个很常见，多轮取并集
    for _ in 0..3 {
        if peers.len() >= 2 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(600));
        merge_peers(&mut peers, discover_peers());
    }
    menu_debug(&format!(
        "install_shell_menu peers={} exe={}",
        peers.len(),
        exe.display()
    ));
    if peers.is_empty() {
        menu_debug("peers empty, keep existing menu untouched");
        return;
    }
    for p in &peers {
        // 指纹只记前 8 位（与界面/日志的脱敏口径一致），完整 64 位不落日志文件。
        // 必须按「字符」截而不是按字节：p.fp 来自同网段任意设备的 UDP 公告，未经验证，
        // 若第 8 个字节正好落在多字节字符中间（如 "中中中" 9 字节，第 8 字节在第三个字内部），
        // 字节切片会 panic —— 而下面真正的白名单校验 is_valid_fp 在这之后才执行，挡不住它。
        let fp_short: String = p.fp.chars().take(8).collect();
        menu_debug(&format!(
            "peer addr={} fp={} name={}",
            p.addr, fp_short, p.name
        ));
    }
    for i in 0..4 {
        for r in roots {
            let key = format!("{r}\\TongchuanMenu_{i}");
            if i >= peers.len() {
                reg_del(&key);
                continue;
            }
            let p = &peers[i];
            // 公告内容来自同网段任意设备，未加校验直接写进注册表动词会被污染：
            // 超长/控制字符写坏菜单、指纹里带引号破坏 command 值。这里过一道白名单，
            // 不合格的条目直接不建菜单（行为仍是固定 exe，不构成代码执行，但要去掉噪声与破坏）。
            if !is_valid_fp(&p.fp) || !is_valid_addr(&p.addr) {
                reg_del(&key);
                continue;
            }
            let label = format!("用通传发送到 {}", sanitize_menu_text(&p.name, 32));
            reg_add(&key, None, &label);
            reg_add(&key, Some("MUIVerb"), &label);
            reg_add(&key, Some("Icon"), &icon_value);
            // 不用 MultiSelectModel=Player：传统动词只认 %1，玩家模型下一个进程
            // 拿不到完整选择（实测不带占位符时一个路径都不给）。保持默认 Document
            // 语义——多选时资源管理器会按每个文件各起一次，每次都带自己的 %1，
            // 文件一个都不丢；文件夹整体右键则是一次发整包。
            // Explorer 的静态动词只有在命令行里出现 %1 这类占位符时才会把选中项传进来；
            // 不带占位符时一个路径都不会给（实测 argv 只有 --send-to/地址/指纹）。
            let cmdline = format!("\"{}\" --send-to {} {} \"%1\"", exe.display(), p.addr, p.fp);
            reg_add(&format!("{key}\\command"), None, &cmdline);
        }
    }
}

/// 指纹必须是 64 位十六进制：写进注册表命令行前先校验，避免脏公告破坏 command 值。
fn is_valid_fp(fp: &str) -> bool {
    fp.len() == 64 && fp.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 地址必须是 `host:port`（port 数字），且不含空白/引号/反斜杠等会破坏命令行的字符。
fn is_valid_addr(addr: &str) -> bool {
    if addr
        .chars()
        .any(|c| c.is_whitespace() || c == '"' || c == '\\' || c == '\'')
    {
        return false;
    }
    match addr.rsplit_once(':') {
        Some((host, port)) => {
            !host.is_empty() && !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit())
        }
        None => false,
    }
}

/// 把公告里的设备名清洗成安全的菜单文本：去掉控制字符与引号、反斜杠，按字符数截断。
fn sanitize_menu_text(name: &str, max_chars: usize) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| !c.is_control() && *c != '"' && *c != '\\' && *c != '&')
        .take(max_chars)
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        "设备".to_string()
    } else {
        cleaned.to_string()
    }
}

/// 右键菜单调进来的发送：不建窗口、不占单实例锁，发完就退。
fn run_send_to(addr: &str, fp: &str, paths: &[String]) -> i32 {
    let mut cmd = Command::new(companion_tc());
    cmd.arg("send")
        .arg("--to")
        .arg(addr)
        .arg("--peer-fp")
        .arg(fp)
        .arg("--identity")
        .arg(data_dir().join("identity"))
        .creation_flags(CREATE_NO_WINDOW);
    for p in paths {
        cmd.arg("--dir").arg(p);
    }
    match cmd.output() {
        Ok(o) if o.status.success() => {
            // 成功也要给回执：以前是静默退出，用户完全不知道发没发出去。
            // 本进程发完即退，弹不了能活 5 秒的窗，交给常驻壳去弹（见 watch_send_toast）。
            queue_send_toast(&parse_send_summary(&String::from_utf8_lossy(&o.stdout)));
            0
        }
        Ok(o) => {
            let mut msg = String::from_utf8_lossy(&o.stderr).trim().to_string();
            if msg.is_empty() {
                msg = String::from_utf8_lossy(&o.stdout).trim().to_string();
            }
            if msg.is_empty() {
                msg = format!("退出码 {}", o.status.code().unwrap_or(-1));
            }
            message_box(
                &format!("发送失败：\n{}", friendly_send_error(&msg)),
                "通传",
                0x10,
            );
            1
        }
        Err(e) => {
            message_box(&format!("调用 tc.exe 失败：{e}"), "通传", 0x10);
            1
        }
    }
}

/// 从 `tc send` 的输出里抠出「发了几个、多大」，拼成一句给人看的话。
/// 认不出就退回一句通用的，绝不因为格式变动就什么都不显示。
fn parse_send_summary(stdout: &str) -> String {
    for line in stdout.lines() {
        let line = line.trim();
        if !line.starts_with("SEND ") {
            continue;
        }
        let mut files = None;
        let mut bytes = None;
        for kv in line.split_whitespace() {
            if let Some((k, v)) = kv.split_once('=') {
                match k {
                    "files" => files = v.parse::<u64>().ok(),
                    "bytes" => bytes = v.parse::<u64>().ok(),
                    _ => {}
                }
            }
        }
        if let Some(n) = files {
            return match bytes {
                Some(b) => format!("已发送 {n} 个文件 · {}", human_bytes(b)),
                None => format!("已发送 {n} 个文件"),
            };
        }
    }
    "发送完成".to_string()
}

/// 给常驻壳留一条「要弹发送回执」的记录。
/// 先写临时文件再改名：壳的轮询线程随时可能来读，直接覆盖会读到半截 JSON。
fn queue_send_toast(text: &str) {
    let dir = data_dir();
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    // seq 单调递增：资源管理器多选文件会按每个文件各起一个 --send-to 进程，
    // 同一毫秒完成的两条 seq 相同会被 watcher 去重；时钟回拨（NTP 校时）同理。
    let last_seq = std::fs::read_to_string(dir.join("send-toast.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v.get("seq").and_then(|x| x.as_u64()))
        .unwrap_or(0);
    let seq = last_seq + 1;
    let body = serde_json::json!({ "seq": seq, "text": text }).to_string();
    // 临时名带 pid：多个 --send-to 进程并发写同一个 tmp 会互相覆盖，甚至把半截 JSON 顶到正式名。
    let tmp = dir.join(format!(
        "send-toast.json.tmp-{}-{}",
        std::process::id(),
        seq
    ));
    if std::fs::write(&tmp, body).is_ok() {
        let _ = std::fs::rename(&tmp, dir.join("send-toast.json"));
    }
}

/// 把 tc.exe 的错误翻成用户能照做的话；认不出来的原样透出，别丢掉诊断信息。
///
/// 中文 Windows 的 WinSock 错误是本地化文案（`由于目标计算机积极拒绝，无法连接。(os error 10061)`），
/// 只匹配英文 `connection refused` 会漏掉，用户看到的就是一串系统原文。所以中英两套关键词都认，
/// 另外补 `os error 1006x` 这类与语言无关的码兜底。
fn friendly_send_error(raw: &str) -> String {
    let low = raw.to_ascii_lowercase();
    // 中文不受 to_ascii_lowercase 影响，直接 contains 原文即可
    let refused = low.contains("connection refused")
        || low.contains("actively refused")
        || raw.contains("积极拒绝")
        || low.contains("os error 10061");
    let timed_out = low.contains("timed out")
        || low.contains("timeout")
        || raw.contains("没有正确答复")
        || low.contains("os error 10060")
        || low.contains("os error 10065");
    let reset = low.contains("connection reset")
        || low.contains("os error 10054")
        || raw.contains("强制关闭了一个现有的连接");
    let hint = if low.contains("untrusted") {
        "对方还没信任这台电脑。到对方的管理页把本机批准为信任设备，或让对方把「信任模式」改成 open 后再试。"
    } else if low.contains("64 hex") || low.contains("fingerprint must") {
        "设备信息过期了（对方可能换了端口）。右键托盘图标选「刷新右键菜单」，然后重新发送。"
    } else if low.contains("failed to fill whole buffer") || raw.contains("没有应答") {
        "对方没有应答：设备可能已离线，或者对方只接受加密连接（先 tc discover 确认指纹）。"
    } else if refused {
        "连不上对方：设备离线，或端口变了。刷新右键菜单后再试。"
    } else if timed_out {
        "对方没有应答：设备可能已离线或不在同一网段。刷新右键菜单后再试。"
    } else if reset {
        "连接被对方中断：对方可能刚退出或被防火墙拦截，稍后重试一次。"
    } else if low.contains("no such file") || low.contains("not found") {
        "选中的文件/文件夹找不到了，可能已被移动或删除。"
    } else {
        return raw.to_string();
    };
    format!("{hint}\n\n（原始信息：{raw}）")
}

use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{LogicalSize, Manager, PhysicalPosition, WebviewUrl, WebviewWindowBuilder};

struct Daemon {
    child: Mutex<Option<Child>>,
    /// Job Object 句柄（isize 存，raw HANDLE 非 Send）；关掉它即连带杀掉 daemon
    job: Mutex<Option<isize>>,
}

/// 右下角提示的状态：最近一次落点与文案，以及一个代号用来取消过期的自动隐藏。
struct ToastState {
    info: Mutex<Option<ToastInfo>>,
    generation: AtomicU64,
    /// 接收根目录（config.toml 的 destination），用于把 history 里的相对根名拼成绝对路径
    dest: PathBuf,
    /// 单实例锁：进程活着期间一直持有，退出（含崩溃）时由系统释放
    _lock: File,
}

#[derive(Clone)]
struct ToastInfo {
    path: String,
    title: String,
    text: String,
}

/// 首次运行在应用数据目录生成 config.toml：落点/端口照默认，信任默认 closed（与其余端一致、不可免鉴权）。
/// 注意：Windows 路径写进 TOML 时反斜杠会被当转义符（`\U` 报 unicode 错），统一转成正斜杠。
fn default_config(data: &std::path::Path) -> String {
    let norm = |p: std::path::PathBuf| p.display().to_string().replace('\\', "/");
    let recv = norm(data.join("received"));
    format!(
        "alias = \"通传PC\"\n\
         listen = \"0.0.0.0:28718\"\n\
         manage = \"0.0.0.0:28719\"\n\
         destination = \"{recv}\"\n\
         allow = [\"{recv}\"]\n\
         identity_dir = \"{id}\"\n\
         log_dir = \"{log}\"\n\
         queue_dir = \"{q}\"\n\
         log_days = 2\n\
         log_level = \"info\"\n\
         trust_mode = \"closed\"\n\
         streams = 4\n\
         // 默认关：与 NAS 安装脚本、核心默认一致。缓存只凭「路径+大小+秒级 mtime」采信，
         // cp -p 覆盖/备份还原会把「内容已变」误判成「没变」而跳过传输 —— 静默漏传，与红线冲突。\n\
         hash_cache = false\n",
        recv = recv,
        id = norm(data.join("identity")),
        log = norm(data.join("logs")),
        q = norm(data.join("queue")),
    )
}

fn start_daemon(app: &tauri::AppHandle, d: &Daemon) -> Result<(), String> {
    let exe = app
        .path()
        .resource_dir()
        .map_err(|e| e.to_string())?
        .join("bin")
        .join("tc.exe");
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&data).map_err(|e| e.to_string())?;
    let cfg = data.join("config.toml");
    if !cfg.exists() {
        std::fs::write(&cfg, default_config(&data)).map_err(|e| e.to_string())?;
    }
    let mut child = Command::new(&exe)
        .arg("daemon")
        .arg("--config")
        .arg(&cfg)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("启动接收进程失败: {e}"))?;
    let pid = child.id();
    // spawn 成功不代表活着：端口被占、config 写坏、杀软拦截都会让 daemon 秒退，
    // 不检查的话管理页白屏、托盘还显示在线，用户无从判断。
    std::thread::sleep(std::time::Duration::from_millis(800));
    if let Ok(Some(_status)) = child.try_wait() {
        return Err(format!(
            "接收进程启动后立刻退出（端口被占、配置写坏或被杀软拦截），详见 {}",
            cfg.parent()
                .unwrap_or(&cfg)
                .join("logs")
                .join("desktop-startup.log")
                .display()
        ));
    }
    *d.child.lock().unwrap() = Some(child);
    // 绑定 Job Object：桌面壳退出/崩溃时系统连带结束 daemon，杜绝孤儿抢端口
    let job = attach_kill_on_close_job(pid);
    if job == 0 {
        // 绑定失败就不要留一个无法随壳退出的 daemon：它会变成孤儿继续占
        // 28718/28719，下次启动抢端口。杀掉刚起的进程并明确报错。
        if let Some(mut c) = d.child.lock().unwrap().take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        return Err(
            "Job Object 绑定失败，已撤销启动（壳退出后无法连带结束 daemon，怕留孤儿占端口）".into(),
        );
    }
    *d.job.lock().unwrap() = Some(job);
    Ok(())
}

/// 启动接收进程失败不能静默：stderr 打一份，应用数据目录的日志也留一份，
/// 否则用户只看到管理页白屏，无从判断后台 daemon 到底起没起来。
fn report_start_error(app: &tauri::AppHandle, err: &str) {
    eprintln!("[通传] 启动接收进程失败: {err}");
    if let Ok(data) = app.path().app_data_dir() {
        let dir = data.join("logs");
        if std::fs::create_dir_all(&dir).is_ok() {
            let _ = std::fs::write(
                dir.join("desktop-startup.log"),
                format!("启动接收进程失败: {err}\n"),
            );
        }
    }
}

fn stop_daemon(d: &Daemon) {
    // 先把 child 从锁里取出来再操作：锁在 `let` 语句结束就释放，
    // 后面的等待/杀进程不会再挡住「重启接收」的调用方。
    let taken = d.child.lock().unwrap().take();
    if let Some(mut handle) = taken {
        // 先尝试优雅关闭（taskkill 不带 /F 发关闭请求，daemon 有机会 flush 历史/队列），
        // 最多等 0.5s 再强杀。原先直接 kill 可能在写 JSONL 中途切断，留下半截记录。
        let pid = handle.id().to_string();
        let _ = Command::new("taskkill")
            .args(["/PID", &pid])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
        for _ in 0..5 {
            match handle.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(100)),
                Err(_) => break,
            }
        }
        let _ = handle.kill();
        let _ = handle.wait();
        // 关掉 Job Object 句柄：若 daemon 还有残留进程会被系统连带终止；随后释放句柄
        if let Some(j) = d.job.lock().unwrap().take() {
            close_job(j);
        }
    }
}

/// 打开（或复用）管理页窗口，直接加载本机 daemon 的管理页。
fn open_ui(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
        return;
    }
    // 管理页端口从 config.toml 读（用户可能改过），不再写死 28719；读不到才回退默认。
    let port = app
        .path()
        .app_data_dir()
        .ok()
        .map(|d| config_manage_port(&d.join("config.toml"), 28719))
        .unwrap_or(28719);
    if let Ok(url) = format!("http://127.0.0.1:{port}/").parse() {
        let _ = WebviewWindowBuilder::new(app, "main", WebviewUrl::External(url))
            .title("通传 · 管理")
            .inner_size(920.0, 780.0)
            .build();
    }
}

/// 只允许一个实例：第二个进程只会再拉一个 daemon 抢同一组端口，
/// 结果是「两个托盘、一半功能不工作」。用锁文件做互斥，进程退出时系统自动释放，
/// 不会留下要手工清掉的僵尸锁。
fn acquire_single_instance(data: &Path) -> Option<File> {
    let lock_path = data.join("desktop.lock");
    let f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .ok()?;
    match f.try_lock() {
        Ok(()) => Some(f),
        Err(_) => None,
    }
}

/// 从 config.toml 读管理页端口（manage = "host:port"），读不到用 fallback。用户改过端口时窗口别指错地方。
fn config_manage_port(cfg: &Path, fallback: u16) -> u16 {
    if let Ok(text) = std::fs::read_to_string(cfg) {
        for line in text.lines() {
            let line = line.trim();
            if !line.starts_with("manage") {
                continue;
            }
            if let Some((_, v)) = line.split_once('=') {
                let v = v.trim().trim_matches(|c| c == '"' || c == '\'');
                if let Some((_, p)) = v.rsplit_once(':') {
                    if let Ok(n) = p.trim().parse::<u16>() {
                        return n;
                    }
                }
            }
        }
    }
    fallback
}

/// 从 config.toml 里取接收根目录；解析不出来就退回应用数据目录下的 received。
fn config_destination(cfg: &Path, fallback: &Path) -> PathBuf {
    if let Ok(text) = std::fs::read_to_string(cfg) {
        for line in text.lines() {
            let line = line.trim();
            if !line.starts_with("destination") {
                continue;
            }
            if let Some(v) = line.split_once('=').map(|(_, v)| v) {
                // 同时剥双引号与单引号：TOML 字面量可能是 'D:/x'（单引号），只剥双引号会带引号返回，
                // 「打开落点目录」拿到带引号路径就打不开。
                let v = v.trim().trim_matches(|c| c == '"' || c == '\'').trim();
                if !v.is_empty() {
                    return PathBuf::from(v.replace('/', "\\"));
                }
            }
        }
    }
    fallback.to_path_buf()
}

fn human_bytes(n: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    if n < 1024 {
        format!("{n} B")
    } else if n < 1024 * 1024 {
        format!("{:.0} KB", n as f64 / 1024.0)
    } else if n < 1024 * 1024 * 1024 {
        format!("{:.1} MB", n as f64 / MB)
    } else {
        format!("{:.2} GB", n as f64 / (MB * 1024.0))
    }
}

/// 把提示窗口摆到当前显示器右下角，避开任务栏。
/// 多屏环境（装了串流/投屏虚拟屏时，Windows 可能把虚拟屏设成「主屏」）按主屏算会弹到
/// 用户看不见的地方，所以优先跟「管理页窗口所在的那块屏」，其次鼠标所在屏，最后才用主屏。
fn place_toast(app: &tauri::AppHandle, w: &tauri::WebviewWindow) {
    let (w_log, h_log) = (360.0f64, 104.0f64);
    let anchor = app
        .cursor_position()
        .ok()
        .and_then(|p| app.monitor_from_point(p.x, p.y).ok().flatten())
        .or_else(|| {
            app.get_webview_window("main")
                .and_then(|m| m.current_monitor().ok().flatten())
        })
        .or_else(|| w.current_monitor().ok().flatten())
        .or_else(|| app.primary_monitor().ok().flatten());
    if let Some(m) = anchor {
        let size = m.size();
        let pos = m.position();
        let scale = m.scale_factor();
        let w_px = (w_log * scale) as i32;
        let h_px = (h_log * scale) as i32;
        let x = pos.x + size.width as i32 - w_px - 20;
        // 任务栏一般 40~60px 高，留 72px 保证不压在上面
        let y = pos.y + size.height as i32 - h_px - 72;
        let _ = w.set_size(LogicalSize::new(w_log, h_log));
        let _ = w.set_position(PhysicalPosition::new(x, y));
    }
}

/// 弹出右下角提示。
/// `title` 决定卡片顶部那行小字（收到 / 已发送）；`secs` 是停留秒数——接收提示 10 秒（用户来得及点开落点），
/// 发送回执 5 秒（发完就知道结果了，不需要点）。
/// 同一时刻只留一张卡：新提示进来就把代号推进，旧计时器读到代号变了就自己作废。
fn show_toast(app: &tauri::AppHandle, target: PathBuf, title: &str, text: String, secs: u64) {
    let st = app.state::<ToastState>();
    *st.info.lock().unwrap() = Some(ToastInfo {
        path: target.display().to_string(),
        title: title.to_string(),
        text,
    });
    let gen = st.generation.fetch_add(1, Ordering::SeqCst) + 1;
    // 注意：这里别写 drop(st)。State 只是个借用包装、没有 Drop 实现，drop 它既不释放锁
    // 也不提前结束借用（clippy::drop_non_drop 会报）。锁在上一行作用域结束时就放掉了。

    let w = match app.get_webview_window("toast") {
        Some(w) => w,
        None => return,
    };
    place_toast(app, &w);
    let _ = w.show();
    // 不抢焦点：用户可能正在别的窗口里打字；提示只在用户主动点它时才有动作
    let _ = w.eval("window.tcToastUpdate&&window.tcToastUpdate()");

    // 到点自动收起；期间又来一条就把代号推进，旧计时器自动作废
    let app2 = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(secs));
        let st = app2.state::<ToastState>();
        if st.generation.load(Ordering::SeqCst) == gen {
            if let Some(w) = app2.get_webview_window("toast") {
                let _ = w.hide();
            }
        }
    });
}

/// 盯住 `--send-to` 留下的回执文件：右键发送是独立短命进程，弹窗必须在常驻壳里做，
/// 否则那个进程一退出，窗口跟着没了（用户只会看到一闪）。
/// 用文件而不是 IPC 的理由：右键进程根本没跑 Tauri，拿不到 IPC 通道；文件两边都能碰。
fn watch_send_toast(app: tauri::AppHandle, path: PathBuf) {
    std::thread::spawn(move || {
        // 记住已经处理过的 seq：壳重启后不该把上一次的旧回执再弹一遍
        let mut last = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|v| v.get("seq").and_then(|x| x.as_u64()))
            .unwrap_or(0);
        loop {
            std::thread::sleep(Duration::from_millis(600));
            let text = match std::fs::read_to_string(&path) {
                Ok(t) => t,
                Err(_) => continue,
            };
            let v: serde_json::Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(_) => continue, // 正写到一半，下一轮再读
            };
            let seq = v.get("seq").and_then(|x| x.as_u64()).unwrap_or(0);
            if seq <= last {
                continue;
            }
            last = seq;
            let msg = v
                .get("text")
                .and_then(|x| x.as_str())
                .unwrap_or("发送完成")
                .to_string();
            let dest = app.state::<ToastState>().dest.clone();
            show_toast(&app, dest, "已发送", msg, 5);
        }
    });
}

/// 盯着 daemon 的 history.jsonl：每出现一条 verified 的接收记录就弹一次提示。
/// 用文件而不是 IPC 的理由：这个文件本来就在写，不额外给 daemon 加接口，
/// 桌面壳被关掉再打开也不会漏掉期间的接收记录（启动时从文件末尾开始，只提示新的）。
fn watch_received(app: tauri::AppHandle, history: PathBuf) {
    std::thread::spawn(move || {
        let mut pos = std::fs::metadata(&history).map(|m| m.len()).unwrap_or(0);
        loop {
            std::thread::sleep(Duration::from_millis(1200));
            let len = match std::fs::metadata(&history) {
                Ok(m) => m.len(),
                Err(_) => continue,
            };
            // 日志被轮转/清空：文件变短，从头读
            if len < pos {
                pos = 0;
            }
            if len == pos {
                continue;
            }
            let mut buf = String::new();
            let mut read_ok = false;
            if let Ok(mut f) = File::open(&history) {
                if f.seek(SeekFrom::Start(pos)).is_ok() {
                    read_ok = f.take(len - pos).read_to_string(&mut buf).is_ok();
                }
            }
            if !read_ok {
                // 读失败（文件被占用/半截 UTF-8）不能推进 pos：否则这段里的完整记录
                // 会被永久跳过，漏弹「收到文件」。下一轮重试。
                continue;
            }
            // 只消费到最后一个完整换行为止：末尾的半行留到下一轮，
            // 避免把「写到一半」的半行当记录解析失败后连带丢掉后面已完整的行。
            let complete_end = buf.rfind('\n').map(|i| i + 1).unwrap_or(0);
            let (complete, _tail) = buf.split_at(complete_end);
            pos += complete.len() as u64;
            for line in complete.lines() {
                let v: serde_json::Value = match serde_json::from_str(line) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if v.get("verified").and_then(|x| x.as_bool()) != Some(true) {
                    continue;
                }
                let files = v.get("files").and_then(|x| x.as_u64()).unwrap_or(0);
                if files == 0 {
                    continue;
                }
                let bytes = v.get("bytes").and_then(|x| x.as_u64()).unwrap_or(0);
                let peer = v
                    .get("peer_name")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                // roots 是相对接收目录的根名；没写就用接收根目录本身
                let first = v
                    .get("roots")
                    .and_then(|x| x.as_array())
                    .and_then(|a| a.first())
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                let dest = app.state::<ToastState>().dest.clone();
                // roots[0] 来自发送方的会话数据，不能直接 join：
                // PathBuf::join 遇到绝对路径/盘符/UNC 会整个替换掉 dest，
                // 于是一个精心构造的根名就能让「打开落点」去开任意目录。
                // 这里只接受「安全的单段/多段相对路径」，其余一律退回接收根目录。
                let target = match safe_rel_under(&dest, &first) {
                    Some(p) => p,
                    None => dest.clone(),
                };
                let mut text = format!("收到 {} 个文件 · {}", files, human_bytes(bytes));
                if !peer.is_empty() {
                    text.push_str(&format!(" · 来自 {peer}"));
                }
                show_toast(&app, target, "收到文件", text, 10);
            }
        }
    });
}

/// 把发送方给的相对根名安全地拼到接收根目录下。
/// 拒绝：绝对路径、盘符（`C:`）、UNC（`\\`）、以及任何 `..` 段——这些都会让 join 逃出接收目录。
fn safe_rel_under(dest: &Path, rel: &str) -> Option<PathBuf> {
    let rel = rel.trim();
    if rel.is_empty() {
        return Some(dest.to_path_buf());
    }
    // 统一分隔符后逐段检查
    let normalized = rel.replace('\\', "/");
    if normalized.starts_with('/') || normalized.contains(':') {
        return None;
    }
    let mut out = dest.to_path_buf();
    for seg in normalized.split('/') {
        // Win32 路径解析会剥掉每段尾随的空格与点（`.. ` 等价于 `..`，`foo.` 等价于 `foo`），
        // 所以必须先按 Windows 的规则归一，再判断是不是 `..`；
        // 否则 `.. /.. /.. ` 这种写法能逐级跳出去。
        let t = seg.trim_end_matches([' ', '.']);
        if t.is_empty() {
            // 原本就是 "." / ".." / "" / 全空格：前两种是穿越，后两种是空段
            if seg.contains("..") {
                return None;
            }
            continue;
        }
        if t == ".." {
            return None;
        }
        // Windows 设备保留名：不是逃逸，但拼出来的路径打不开，直接拒掉更好排障
        let upper = t.to_ascii_uppercase();
        let base = upper.split('.').next().unwrap_or("");
        let reserved = matches!(base, "CON" | "PRN" | "AUX" | "NUL")
            || (base.len() == 4
                && (base.starts_with("COM") || base.starts_with("LPT"))
                && base.as_bytes()[3].is_ascii_digit());
        if reserved {
            return None;
        }
        out.push(t);
    }
    Some(out)
}

#[tauri::command]
fn toast_info(state: tauri::State<ToastState>) -> serde_json::Value {
    match state.info.lock().unwrap().clone() {
        Some(i) => serde_json::json!({ "path": i.path, "title": i.title, "text": i.text }),
        None => serde_json::json!({ "path": "", "title": "", "text": "" }),
    }
}

/// 点击提示：用资源管理器打开这次的实际落点目录，然后收起提示。
#[tauri::command]
fn open_toast(app: tauri::AppHandle, state: tauri::State<ToastState>) -> Result<(), String> {
    let path = state
        .info
        .lock()
        .unwrap()
        .as_ref()
        .map(|i| i.path.clone())
        .unwrap_or_default();
    if let Some(w) = app.get_webview_window("toast") {
        let _ = w.hide();
    }
    if path.is_empty() {
        return Ok(());
    }
    Command::new("explorer.exe")
        .arg(&path)
        .spawn()
        .map_err(|e| format!("打开落点目录失败: {e}"))?;
    Ok(())
}

fn main() {
    // 右键菜单与命令行入口：这些分支必须在建 Tauri 之前处理，
    // 否则右键一次就会起一个窗口 + 一个 daemon，还抢单实例锁。
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if let Some(pos) = argv.iter().position(|a| a == "--send-to") {
        if argv.len() >= pos + 3 {
            let addr = argv[pos + 1].clone();
            let fp = argv[pos + 2].clone();
            // Explorer 对驱动器根（C:\）代入 "%1" 时得到 `"C:\"`，末尾的 \" 被
            // CommandLineToArgvW 当转义引号，参数变成 `C:\"` 无效路径。Windows 路径
            // 不含引号，去掉尾部引号即可；盘符根再补回反斜杠。
            let paths: Vec<String> = argv[pos + 3..]
                .iter()
                .map(|p| {
                    let t = p.trim_end_matches('"');
                    if t.len() == 2 && t.as_bytes()[1] == b':' {
                        format!("{t}\\")
                    } else {
                        t.to_string()
                    }
                })
                .collect();
            if paths.is_empty() {
                message_box("没有拿到要发送的文件：请在资源管理器里先选中文件（或文件夹），再右键点「用通传发送到 …」。", "通传", 0x30);
                std::process::exit(2);
            }
            std::process::exit(run_send_to(&addr, &fp, &paths));
        }
        message_box(
            "参数不完整：--send-to <地址> <指纹> <路径...>",
            "通传",
            0x10,
        );
        std::process::exit(2);
    }
    if argv.iter().any(|a| a == "--refresh-menu") {
        install_shell_menu();
        return;
    }

    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            toast_info,
            open_toast,
            update::update_check,
            update::update_start,
            update::update_cancel,
            update::update_install,
            update::update_open,
            update::update_hide,
            update::update_later
        ])
        .setup(|app| {
            let handle = app.handle().clone();
            let data = app.path().app_data_dir()?;
            std::fs::create_dir_all(&data)?;

            // 单实例：拿不到锁说明已经有一个在跑，直接退出，别再拉第二个 daemon
            let lock = match acquire_single_instance(&data) {
                Some(f) => f,
                None => {
                    eprintln!("[通传] 已有实例在运行，本进程退出");
                    std::process::exit(0);
                }
            };

            let cfg = data.join("config.toml");
            let dest = config_destination(&cfg, &data.join("received"));
            app.manage(ToastState {
                info: Mutex::new(None),
                generation: AtomicU64::new(0),
                dest: dest.clone(),
                _lock: lock,
            });
            // 软件内更新：缓存与下载进程号（启动静默检查与窗口手动检查共用）
            app.manage(update::UpdateState::default());
            // 必须先注册再取：下面 start_daemon 以及托盘菜单都要 state::<Daemon>()
            app.manage(Daemon {
                child: Mutex::new(None),
                job: Mutex::new(None),
            });

            if let Err(e) = start_daemon(&handle, &app.state::<Daemon>()) {
                report_start_error(&handle, &e);
            }

            // 右下角提示窗：先建好但藏起来，收到文件时再摆位置显示，避免弹窗时卡一下
            let _ = WebviewWindowBuilder::new(app, "toast", WebviewUrl::App("toast.html".into()))
                .title("通传")
                .inner_size(360.0, 104.0)
                .decorations(false)
                .always_on_top(true)
                .skip_taskbar(true)
                .resizable(false)
                .visible(false)
                .build();

            // 更新窗口：同样先建好藏起来，托盘点「检查更新…」或启动检查发现有新版时再亮
            let _ = WebviewWindowBuilder::new(app, "update", WebviewUrl::App("update.html".into()))
                .title("通传更新")
                .inner_size(560.0, 470.0)
                .resizable(false)
                .visible(false)
                .center()
                .build();

            watch_received(handle.clone(), data.join("logs").join("history.jsonl"));
            // 右键发送的回执：发送进程发完就退，弹窗由这里负责
            watch_send_toast(handle.clone(), data.join("send-toast.json"));

            // 右键菜单交给后台线程：discover 要等 2 秒，别拖慢开窗
            std::thread::spawn(install_shell_menu);

            // 给 daemon 一点启动时间再开窗，避免白屏
            std::thread::sleep(Duration::from_millis(1200));
            open_ui(&handle);
            // 启动静默检查：6 秒后再查，避开启动高峰；有新版本才亮更新窗口
            update::startup_check(handle.clone());

            let open = MenuItem::with_id(app, "open", "打开管理页", true, None::<&str>)?;
            let upd = MenuItem::with_id(app, "update", "检查更新…", true, None::<&str>)?;
            let restart = MenuItem::with_id(app, "restart", "重启接收", true, None::<&str>)?;
            let menu_refresh = MenuItem::with_id(app, "menu", "刷新右键菜单", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "退出（停止接收）", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&open, &upd, &restart, &menu_refresh, &quit])?;

            let icon = app
                .default_window_icon()
                .cloned()
                .ok_or_else(|| tauri::Error::AssetNotFound("icon".into()))?;

            TrayIconBuilder::new()
                .icon(icon)
                .menu(&menu)
                // 左键留给「打开管理页」，菜单只走右键；否则左键会同时弹菜单
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id().as_ref() {
                    "open" => open_ui(app),
                    "update" => update::show_window(app),
                    "restart" => {
                        let d = app.state::<Daemon>();
                        stop_daemon(&d);
                        std::thread::sleep(Duration::from_millis(400));
                        if let Err(e) = start_daemon(app, &d) {
                            report_start_error(app, &e);
                        }
                    }
                    "menu" => {
                        // 换了网络/对方改了地址后点一下就能重建菜单，不用重启应用
                        std::thread::spawn(install_shell_menu);
                    }
                    "quit" => {
                        stop_daemon(&app.state::<Daemon>());
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    // v1.4.1：只认「左键抬起」。原来任何按键（含右键、按下）都会开窗，
                    // 右键弹菜单时窗口抢焦点，菜单就一闪没了
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        open_ui(tray.app_handle());
                    }
                })
                .build(app)?;
            Ok(())
        })
        .on_window_event(|window, event| {
            match event {
                tauri::WindowEvent::CloseRequested { api, .. } => {
                    // 关窗不退出，缩到托盘继续接收；提示窗同理只隐藏
                    api.prevent_close();
                    let _ = window.hide();
                }
                // v1.4.1：资源管理器拖进来的文件/文件夹交给页面排队。
                // 只有主窗口接：提示窗/更新窗也收拖放的话，会往发送列表里塞重复项。
                // 用 match guard 而不是里层 if，行为相同但不嵌套。
                tauri::WindowEvent::DragDrop(tauri::DragDropEvent::Drop { paths, .. })
                    if window.label() == "main" =>
                {
                    let list: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
                    if let Ok(json) = serde_json::to_string(&list) {
                        // eval 在 WebviewWindow 上；拿同一个窗口的 webview 句柄注入
                        if let Some(w) = window.app_handle().get_webview_window("main") {
                            let _ = w.eval(format!("window.tcDrop&&window.tcDrop({json})"));
                            let _ = w.set_focus();
                        }
                    }
                }
                _ => {}
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn friendly_error_chinese_refused() {
        // 中文 Windows 的 WSAECONNREFUSED 原文（用户实际看到的那句）
        let raw = "ERROR: 由于目标计算机积极拒绝，无法连接。 (os error 10061)";
        assert!(
            friendly_send_error(raw).starts_with("连不上对方"),
            "{}",
            friendly_send_error(raw)
        );
    }

    #[test]
    fn friendly_error_english_refused() {
        assert!(friendly_send_error("connection refused").starts_with("连不上对方"));
    }

    #[test]
    fn friendly_error_chinese_timeout() {
        let raw = "由于连接方在一段时间后没有正确答复或连接的主机没有反应，连接尝试失败。 (os error 10060)";
        assert!(
            friendly_send_error(raw).starts_with("对方没有应答"),
            "{}",
            friendly_send_error(raw)
        );
    }

    #[test]
    fn friendly_error_unknown_passthrough() {
        // 认不出的错误必须原样透出，不能吞掉诊断信息
        assert_eq!(friendly_send_error("some weird error"), "some weird error");
    }

    #[test]
    fn parse_summary_ok() {
        let out = "SEND txn=abc files=3 bytes=1048576 blocks=2 packs=1 streams=1 skipped=0 墙钟=5ms 均速=1.0MB/s 扫描=1ms 数据=2ms 等裁决=1ms dest=已选文件 verdict=OK";
        assert_eq!(parse_send_summary(out), "已发送 3 个文件 · 1.0 MB");
    }

    #[test]
    fn parse_summary_fallback() {
        assert_eq!(parse_send_summary("garbage output"), "发送完成");
    }
}
