//! 软件内更新：查 GitHub Release → 选本平台资产 → 下载 → SHA-256 校验。
//!
//! 这一层只做「知道有没有新版、把安装包安全地拿到本地」，不负责安装：
//! 安卓由 Kotlin 侧拉起系统安装器，Windows 由桌面壳静默跑 NSIS，CLI 只给判断与下载。
//!
//! 约定（与发布流程一致，改发布流程时一起改这里）：
//! - 资产按**后缀**匹配（`*.apk` / `*setup.exe` / `*.fpk`），不写死文件名；
//!   历史上中文产品名上传后会被 GitHub 抹成 `_1.6.3_x64-setup.exe`，靠名字前缀匹配必翻车。
//! - 校验值取 GitHub API 的资产 `digest`（`sha256:<hex>`）。没有校验值就不允许自动安装。
//! - 123 网盘只作为「备用入口」：优先从 Release 正文里找分享链接，找不到再用内置常量。

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::Value;

use crate::http;

/// 仓库固定为公开仓；换仓需要同时改发布流程与这里。
pub const REPO: &str = "IVAI8605/tongchuan";
pub const API_LATEST: &str = "https://api.github.com/repos/IVAI8605/tongchuan/releases/latest";
pub const RELEASES_PAGE: &str = "https://github.com/IVAI8605/tongchuan/releases";
/// 123 网盘分享页（备用入口）。发布时如果没在 Release 正文里写链接，就回退到这里。
/// 留空表示暂不提供备用入口；用户建好公开分享后填。
pub const MIRROR_123PAN: &str = "";
const CHECK_TIMEOUT: Duration = Duration::from_secs(10);
/// 安装包下载总时限（GitHub 在国内可能很慢，给够但不能无限等）
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const PROGRESS_STEP: u64 = 256 * 1024;

/// 三段数字版本号。只支持 `MAJOR.MINOR.PATCH`，预发布后缀不参与比较（发布流程不产预发布）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl Version {
    pub fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim();
        let s = s
            .strip_prefix('v')
            .or_else(|| s.strip_prefix('V'))
            .unwrap_or(s);
        let mut it = s.split('.');
        let major = it.next()?.parse().ok()?;
        let minor = it.next()?.parse().ok()?;
        let patch = it.next()?.parse().ok()?;
        if it.next().is_some() {
            return None;
        }
        Some(Version {
            major,
            minor,
            patch,
        })
    }

    pub fn as_string(&self) -> String {
        format!("{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssetKind {
    AndroidApk,
    WindowsSetup,
    LinuxFpk,
}

impl AssetKind {
    /// 当前编译目标对应的安装包类型；其他平台（例如测试里的 wasm）返回 None。
    pub fn for_current_platform() -> Option<Self> {
        if cfg!(target_os = "android") {
            Some(AssetKind::AndroidApk)
        } else if cfg!(target_os = "windows") {
            Some(AssetKind::WindowsSetup)
        } else if cfg!(target_os = "linux") {
            Some(AssetKind::LinuxFpk)
        } else {
            None
        }
    }

    fn matches(self, name: &str) -> bool {
        let lower = name.to_ascii_lowercase();
        match self {
            AssetKind::AndroidApk => lower.ends_with(".apk"),
            // NSIS 产物在不同版本里叫 `通传_1.6.3_x64-setup.exe` 或 `_1.6.3_x64-setup.exe`
            AssetKind::WindowsSetup => lower.ends_with("setup.exe"),
            AssetKind::LinuxFpk => lower.ends_with(".fpk"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            AssetKind::AndroidApk => "android.apk",
            AssetKind::WindowsSetup => "windows-setup.exe",
            AssetKind::LinuxFpk => "linux.fpk",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Asset {
    pub name: String,
    pub size: u64,
    pub sha256: Option<String>,
    pub url: String,
}

#[derive(Debug, Clone)]
pub struct Release {
    pub tag: String,
    pub version: Version,
    pub notes: String,
    pub page: String,
    pub published_at: String,
    pub prerelease: bool,
    pub assets: Vec<Asset>,
}

#[derive(Debug, Clone)]
pub struct CheckResult {
    pub current: Version,
    pub release: Option<Release>,
    pub available: bool,
    /// 检查失败时给用户看的可读原因；成功时为 None。
    pub error: Option<String>,
}

impl CheckResult {
    pub fn latest_version(&self) -> Option<Version> {
        self.release.as_ref().map(|r| r.version)
    }

    /// 给当前平台挑安装包；没有对应资产时返回 None。
    pub fn asset_for(&self, kind: AssetKind) -> Option<&Asset> {
        self.release
            .as_ref()
            .and_then(|r| pick_asset(&r.assets, kind))
    }

    /// 123 网盘备用入口：正文里有就用正文的，否则用内置常量。
    pub fn mirror_url(&self) -> Option<String> {
        self.release
            .as_ref()
            .and_then(|r| mirror_from_notes(&r.notes))
            .or_else(|| {
                if MIRROR_123PAN.is_empty() {
                    None
                } else {
                    Some(MIRROR_123PAN.to_string())
                }
            })
    }
}

fn parse_sha256_digest(d: &str) -> Option<String> {
    let hex = d.strip_prefix("sha256:")?;
    if hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(hex.to_ascii_lowercase())
    } else {
        None
    }
}

fn parse_asset(v: &Value) -> Option<Asset> {
    let name = v.get("name")?.as_str()?.to_string();
    let url = v.get("browser_download_url")?.as_str()?.to_string();
    let size = v.get("size").and_then(|x| x.as_u64()).unwrap_or(0);
    let sha256 = v
        .get("digest")
        .and_then(|x| x.as_str())
        .and_then(parse_sha256_digest);
    Some(Asset {
        name,
        size,
        sha256,
        url,
    })
}

/// 解析 `/releases/latest` 的响应。字段缺失按错误处理，避免把「空版本」当成可更新。
pub fn parse_release(json: &str) -> Result<Release, String> {
    let v: Value = serde_json::from_str(json).map_err(|e| format!("更新信息不是合法 JSON: {e}"))?;
    let tag = v
        .get("tag_name")
        .and_then(|x| x.as_str())
        .ok_or_else(|| "更新信息缺少 tag_name".to_string())?
        .to_string();
    let version = Version::parse(&tag).ok_or_else(|| format!("版本号无法解析: {tag}"))?;
    let notes = v
        .get("body")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let page = v
        .get("html_url")
        .and_then(|x| x.as_str())
        .unwrap_or(RELEASES_PAGE)
        .to_string();
    let published_at = v
        .get("published_at")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let prerelease = v
        .get("prerelease")
        .and_then(|x| x.as_bool())
        .unwrap_or(false);
    let draft = v.get("draft").and_then(|x| x.as_bool()).unwrap_or(false);
    if draft {
        return Err("最新发布是草稿，不应出现在更新检查里".to_string());
    }
    let assets = v
        .get("assets")
        .and_then(|x| x.as_array())
        .map(|arr| arr.iter().filter_map(parse_asset).collect())
        .unwrap_or_default();
    Ok(Release {
        tag,
        version,
        notes,
        page,
        published_at,
        prerelease,
        assets,
    })
}

pub fn pick_asset(assets: &[Asset], kind: AssetKind) -> Option<&Asset> {
    assets.iter().find(|a| kind.matches(&a.name))
}

/// 从 Release 正文里找 123 网盘分享链接。
/// 兼容 `123pan.com`、`123865.com`、`123684.com` 等官方镜像域名；只认 http(s) 链接。
pub fn mirror_from_notes(notes: &str) -> Option<String> {
    // 正文里链接前面常有中文（「123 网盘：https://…」），不能只按空格切 token，
    // 这里直接扫 http(s) 起点，按「空白 + 常见分隔符」截断。
    for (idx, _) in notes.match_indices("http") {
        let rest = &notes[idx..];
        if !(rest.starts_with("http://") || rest.starts_with("https://")) {
            continue;
        }
        let end = rest
            .char_indices()
            .find(|(_, c)| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '"' | '\''
                            | '<'
                            | '>'
                            | '`'
                            | '('
                            | ')'
                            | '['
                            | ']'
                            | '，'
                            | '。'
                            | '；'
                            | '）'
                            | '】'
                            | '|'
                            | ','
                            | ';'
                    )
            })
            .map(|(i, _)| i)
            .unwrap_or(rest.len());
        let token = rest[..end].trim_end_matches(['.', ',', ';', ')', '，', '。', '；', '*', '`']);
        // 按 host 精确匹配，不能用子串：`https://evil.example/123pan.com` 会命中
        // contains 被当成官方镜像展示，用户一点就中招。只认域名本身或其子域。
        let host = token
            .split_once("://")
            .map(|(_, rest)| rest)
            .unwrap_or(token)
            .split(['/', '?', '#'])
            .next()
            .unwrap_or("")
            .rsplit('@')
            .next()
            .unwrap_or("")
            .split(':')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        const OFFICIAL_MIRRORS: &[&str] = &["123pan.com", "123865.com", "123684.com", "123912.com"];
        if OFFICIAL_MIRRORS
            .iter()
            .any(|d| host == *d || host.ends_with(&format!(".{d}")))
        {
            return Some(token.to_string());
        }
    }
    None
}

/// 检查更新入口：网络/解析失败都不 panic，统一放进 `error` 交给 UI。
pub fn check(current: &Version, api: Option<&str>, timeout: Duration) -> CheckResult {
    let url = api
        .map(|s| s.to_string())
        .or_else(|| std::env::var("TC_UPDATE_API").ok())
        .unwrap_or_else(|| API_LATEST.to_string());
    let resp = match http::get(&url, timeout) {
        Ok(r) => r,
        Err(e) => {
            return CheckResult {
                current: *current,
                release: None,
                available: false,
                error: Some(format!("连不上更新服务器：{e}")),
            }
        }
    };
    if resp.status != 200 {
        let msg = if resp.status == 403 || resp.status == 429 {
            "更新服务器限制访问（可能是网络代理或请求过频），请稍后再试或走备用下载".to_string()
        } else {
            format!("更新服务器返回 HTTP {}", resp.status)
        };
        return CheckResult {
            current: *current,
            release: None,
            available: false,
            error: Some(msg),
        };
    }
    let text = match String::from_utf8(resp.body) {
        Ok(t) => t,
        Err(_) => {
            return CheckResult {
                current: *current,
                release: None,
                available: false,
                error: Some("更新信息编码异常".to_string()),
            }
        }
    };
    match parse_release(&text) {
        Ok(rel) if rel.prerelease => CheckResult {
            current: *current,
            available: false,
            release: Some(rel),
            error: None,
        },
        Ok(rel) => CheckResult {
            current: *current,
            available: rel.version > *current,
            release: Some(rel),
            error: None,
        },
        Err(e) => CheckResult {
            current: *current,
            release: None,
            available: false,
            error: Some(e),
        },
    }
}

pub fn check_default(current: &Version) -> CheckResult {
    check(current, None, CHECK_TIMEOUT)
}

/// 安装包落盘用的文件名：只取资产名里的最后一段，拒绝路径穿越。
fn safe_file_name(name: &str) -> Option<String> {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    if base.is_empty() || base == "." || base == ".." || base.contains('\0') {
        return None;
    }
    // 盘符相对名（`C:xxx-setup.exe`）必须拒：`PathBuf::push` 遇到带 prefix 的路径会
    // 整个替换掉 base，最终落点跑到 updates 目录之外（相对于当前工作目录所在盘）。
    if base.contains(':') {
        return None;
    }
    Some(base.to_string())
}

#[derive(Debug, Clone)]
pub struct DownloadReport {
    pub path: PathBuf,
    pub bytes: u64,
    pub sha256: String,
}

/// 同一个更新包只允许一个下载任务在跑。
/// 以前没有这道闸，两次并发会互相删/写同一个 `.part`，最后两边都校验失败，
/// 更糟的是先完成的那个可能把别人正在写的文件重命名走。全局单槽足够了——
/// 更新包本来就是单文件、单目标，没必要按路径做更细的锁。
static DOWNLOAD_GUARD: Mutex<()> = Mutex::new(());

/// 下载并校验一个资产。`progress(done, total)` 每 256 KB 触发一次。
/// 先写 `<name>.part`，校验通过才 rename；失败会删掉临时文件。
/// 并发保护与 http 细节都收在 `download_with` 里，方便测试注入慢速下载。
pub fn download_asset(
    asset: &Asset,
    dest_dir: &Path,
    progress: impl FnMut(u64, u64),
) -> Result<DownloadReport, String> {
    // 更新包必须走 https：SHA-256 虽来自 HTTPS API，但明文链接本身会被 DNS 污染/
    // 透明代理劫持。通用 HTTP 客户端仍支持 http（其它用途），只在这里收紧。
    if !asset
        .url
        .trim()
        .to_ascii_lowercase()
        .starts_with("https://")
    {
        return Err(format!("拒绝非 https 的更新包链接：{}", asset.url));
    }
    download_with(asset, dest_dir, progress, |url, timeout, on_chunk| {
        http::download(url, timeout, on_chunk)
    })
}

fn download_with<F>(
    asset: &Asset,
    dest_dir: &Path,
    mut progress: impl FnMut(u64, u64),
    mut fetch: F,
) -> Result<DownloadReport, String>
where
    F: FnMut(
        &str,
        Duration,
        &mut dyn FnMut(&[u8]) -> std::io::Result<()>,
    ) -> std::io::Result<(u16, u64)>,
{
    // try_lock 的 Err 有两种语义：WouldBlock = 真的在下载；Poisoned = 上一轮线程 panic 过。
    // 以前一把 map_err 会把两者都报成「已在下载」，一次 panic 之后这辈子的下载都被拒，
    // 只能重启进程。中毒锁里没有半截状态要保，直接取回内部值继续用。
    let _busy = match DOWNLOAD_GUARD.try_lock() {
        Ok(guard) => guard,
        Err(std::sync::TryLockError::WouldBlock) => {
            return Err("已有更新包正在下载，请等它结束".to_string())
        }
        Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
    };
    let expected = asset.sha256.as_ref().ok_or_else(|| {
        "这个版本没有提供 SHA-256 校验值，出于安全不自动下载，请用备用下载链接手动安装".to_string()
    })?;
    let name = safe_file_name(&asset.name).ok_or_else(|| "安装包文件名不合法".to_string())?;
    fs::create_dir_all(dest_dir).map_err(|e| format!("建下载目录失败: {e}"))?;
    let final_path = dest_dir.join(&name);
    let part_path = dest_dir.join(format!(".{name}.part"));
    let _ = fs::remove_file(&part_path);

    let mut file = fs::File::create(&part_path).map_err(|e| format!("创建临时文件失败: {e}"))?;
    let mut hasher = ring::digest::Context::new(&ring::digest::SHA256);
    let mut done: u64 = 0;
    let mut last_report: u64 = 0;
    let total = asset.size;
    progress(0, total);

    let result = fetch(&asset.url, DOWNLOAD_TIMEOUT, &mut |chunk| {
        file.write_all(chunk)?;
        hasher.update(chunk);
        done += chunk.len() as u64;
        if done - last_report >= PROGRESS_STEP {
            last_report = done;
            progress(done, total);
        }
        Ok(())
    });

    let (status, received) = match result {
        Ok(v) => v,
        Err(e) => {
            let _ = fs::remove_file(&part_path);
            return Err(format!("下载中断：{e}"));
        }
    };
    if status != 200 {
        let _ = fs::remove_file(&part_path);
        return Err(format!("下载失败：服务器返回 HTTP {status}"));
    }
    if let Err(e) = file.flush() {
        let _ = fs::remove_file(&part_path);
        return Err(format!("写入安装包失败: {e}"));
    }
    drop(file);
    if total > 0 && received != total {
        let _ = fs::remove_file(&part_path);
        return Err(format!(
            "下载不完整：期望 {total} 字节，实际 {received} 字节"
        ));
    }
    let got = hasher.finish().as_ref().to_vec();
    let got_hex: String = got.iter().map(|b| format!("{b:02x}")).collect();
    if &got_hex != expected {
        let _ = fs::remove_file(&part_path);
        return Err(format!(
            "安装包校验失败（sha256 不一致），已丢弃。可能被篡改或下载被截断。\n期望 {expected}\n实际 {got_hex}"
        ));
    }
    fs::rename(&part_path, &final_path).map_err(|e| {
        let _ = fs::remove_file(&part_path);
        format!("保存安装包失败: {e}")
    })?;
    progress(received, received);
    Ok(DownloadReport {
        path: final_path,
        bytes: received,
        sha256: got_hex,
    })
}

/// 当前进程版本（编译期写入，与 Cargo workspace 版本一致）。
pub fn current_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or(Version {
        major: 0,
        minor: 0,
        patch: 0,
    })
}

impl std::fmt::Display for AssetKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha256_hex(bytes: &[u8]) -> String {
        let d = ring::digest::digest(&ring::digest::SHA256, bytes);
        d.as_ref().iter().map(|b| format!("{b:02x}")).collect()
    }

    const SAMPLE: &str = r#"{
      "tag_name": "v1.7.0",
      "body": "说明\n\n123 网盘：https://www.123pan.com/s/abcd-1234",
      "html_url": "https://github.com/IVAI8605/tongchuan/releases/tag/v1.7.0",
      "published_at": "2026-12-02T00:00:00Z",
      "prerelease": false,
      "draft": false,
      "assets": [
        {"name":"tongchuan-1.7.0-android.apk","size":100,"digest":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","browser_download_url":"https://example.com/a.apk"},
        {"name":"_1.7.0_x64-setup.exe","size":200,"digest":"sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","browser_download_url":"https://example.com/setup.exe"},
        {"name":"tongchuan-1.7.0-linux-x64.fpk","size":300,"digest":null,"browser_download_url":"https://example.com/a.fpk"}
      ]
    }"#;

    #[test]
    fn version_parses_and_orders() {
        assert_eq!(Version::parse("v1.7.0").unwrap().as_string(), "1.7.0");
        assert_eq!(
            Version::parse("1.6.3").unwrap(),
            Version {
                major: 1,
                minor: 6,
                patch: 3
            }
        );
        assert!(Version::parse("1.7").is_none());
        assert!(Version::parse("abc").is_none());
        assert!(Version::parse("1.10.0").unwrap() > Version::parse("1.9.9").unwrap());
        assert!(Version::parse("2.0.0").unwrap() > Version::parse("1.99.99").unwrap());
    }

    #[test]
    fn parses_release_and_picks_assets_by_suffix() {
        let rel = parse_release(SAMPLE).unwrap();
        assert_eq!(rel.version.as_string(), "1.7.0");
        assert_eq!(rel.assets.len(), 3);
        assert_eq!(
            pick_asset(&rel.assets, AssetKind::AndroidApk).unwrap().name,
            "tongchuan-1.7.0-android.apk"
        );
        assert_eq!(
            pick_asset(&rel.assets, AssetKind::WindowsSetup)
                .unwrap()
                .name,
            "_1.7.0_x64-setup.exe"
        );
        // 没有 digest 的资产也必须解析出来，只是不允许自动安装
        assert!(pick_asset(&rel.assets, AssetKind::LinuxFpk)
            .unwrap()
            .sha256
            .is_none());
    }

    #[test]
    fn rejects_bad_release_payloads() {
        assert!(parse_release("{}").is_err());
        assert!(parse_release("not json").is_err());
        assert!(parse_release(r#"{"tag_name":"v1.7.0","draft":true}"#).is_err());
    }

    #[test]
    fn finds_123pan_mirror_in_notes() {
        assert_eq!(
            mirror_from_notes(SAMPLE).as_deref(),
            Some("https://www.123pan.com/s/abcd-1234")
        );
        assert_eq!(
            mirror_from_notes("备用：**https://www.123pan.com/s/xyz**").as_deref(),
            Some("https://www.123pan.com/s/xyz")
        );
        assert!(mirror_from_notes("只有 GitHub https://github.com/x/y").is_none());
    }

    #[test]
    fn sha256_matches_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn rejects_path_like_asset_names() {
        assert!(safe_file_name("../../evil.exe").is_some());
        assert_eq!(safe_file_name("../../evil.exe").unwrap(), "evil.exe");
        assert!(safe_file_name("").is_none());
        assert!(safe_file_name("..").is_none());
    }

    #[test]
    fn check_reports_error_instead_of_panicking() {
        // 指向一个必然连不上的本地端口：应返回 error 而不是 panic
        let r = check(
            &Version {
                major: 1,
                minor: 0,
                patch: 0,
            },
            Some("http://127.0.0.1:1/latest"),
            Duration::from_millis(300),
        );
        assert!(r.error.is_some());
        assert!(!r.available);
    }

    /// 下载用例共用进程级全局锁，测试默认并行会互相抢锁，这里统一串行。
    fn download_tests_serial() -> std::sync::MutexGuard<'static, ()> {
        static GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        GATE.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 慢速假下载：睡一会儿再把内容喂给 sink，用来把并发窗口撑开。
    fn slow_fetch(
        body: Vec<u8>,
    ) -> impl FnMut(
        &str,
        Duration,
        &mut dyn FnMut(&[u8]) -> std::io::Result<()>,
    ) -> std::io::Result<(u16, u64)> {
        move |_url, _timeout, on_chunk| {
            std::thread::sleep(Duration::from_millis(400));
            on_chunk(&body)?;
            Ok((200, body.len() as u64))
        }
    }

    #[test]
    fn concurrent_downloads_do_not_share_the_same_part_file() {
        // 回归：以前没有并发闸，两次下载会互相删/写同一个 `.part`，结果两边都失败。
        // 现在第二个必须立刻被挡下，且第一个仍能正常落盘。
        let _serial = download_tests_serial();
        let dir = std::env::temp_dir().join(format!("tc-update-concurrent-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let body = b"hello".to_vec();
        let asset = Asset {
            name: "tongchuan-test.apk".to_string(),
            size: body.len() as u64,
            sha256: Some(sha256_hex(&body)),
            url: "https://example.com/test.apk".to_string(),
        };

        let (dir1, asset1, body1) = (dir.clone(), asset.clone(), body.clone());
        let first =
            std::thread::spawn(move || download_with(&asset1, &dir1, |_, _| {}, slow_fetch(body1)));
        std::thread::sleep(Duration::from_millis(100));
        let second = download_with(&asset, &dir, |_, _| {}, slow_fetch(body.clone()));

        let first = first.join().expect("第一个下载线程不应 panic");
        assert!(first.is_ok(), "第一个下载应成功: {:?}", first.err());
        let err = second.expect_err("并发的第二个下载必须被挡下");
        assert!(
            err.contains("正在下载"),
            "错误信息应说明已有下载在进行: {err}"
        );
        assert!(
            dir.join("tongchuan-test.apk").exists(),
            "第一个任务的成品应已落盘"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_panicked_download_does_not_wedge_later_downloads() {
        // 回归：下载线程 panic 会把全局锁毒死。旧实现用 map_err 一把抓 try_lock 的 Err，
        // 中毒也报「已在下载」，此后所有下载永久失败，只能重启进程。
        let _serial = download_tests_serial();
        let dir = std::env::temp_dir().join(format!("tc-update-poison-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let body = b"hello".to_vec();
        let asset = Asset {
            name: "tongchuan-test.apk".to_string(),
            size: body.len() as u64,
            sha256: Some(sha256_hex(&body)),
            url: "https://example.com/test.apk".to_string(),
        };

        let (dir1, asset1) = (dir.clone(), asset.clone());
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            download_with(
                &asset1,
                &dir1,
                |_, _| {},
                |_url, _t, _sink| panic!("模拟下载过程中线程崩了"),
            )
        }));
        assert!(panicked.is_err(), "用例前提：第一轮必须真的 panic");

        let retry = download_with(&asset, &dir, |_, _| {}, slow_fetch(body));
        assert!(
            retry.is_ok(),
            "锁中毒后下一次下载必须还能开始，不能永久拒绝: {:?}",
            retry.err()
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
