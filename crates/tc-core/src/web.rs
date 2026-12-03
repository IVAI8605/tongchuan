//! v0.3 管理页：静态 HTML 直接编译进二进制，零构建、无 CDN、无运行时前端依赖。
//! 只用一个极小的 HTTP/1.1 服务，不引入 Web 框架，方便在无 GUI 的 NAS 上单文件部署。

use crate::daemon::{DaemonState, PeerInfo};
use crate::queue::now_secs;
use crate::trust::{TrustEvent, TrustedPeer};
use serde::Serialize;
use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};
use std::thread;

/// 管理页本体。所有颜色/字体走 :root 变量；内容默认全部可见（关掉脚本也能读到信息）。
/// 页面只显示后端真实返回的数据，不摆任何编造的数字、徽标或装饰性状态点。
const PAGE: &str = include_str!("../assets/web.html");

const SETUP_PAGE: &str = include_str!("../assets/setup.html");

const LOGIN_PAGE: &str = include_str!("../assets/login.html");

#[derive(Serialize)]
struct Status<'a> {
    version: &'a str,
    alias: String,
    listen: String,
    uptime_secs: i64,
    fingerprint: String,
    auto_accept: bool,
    current: Option<serde_json::Value>,
    peers: Vec<PeerInfo>,
}

// ── 管理页 API 响应契约（v0.21.0）
//
// 原先这些响应是 serde_json::json! 动态构造的，字段名只存在于字面量里：
// 改错字段名编译不报错、前端也看不出来，只能靠人肉对着页面数。
// 这里改为具名 struct，字段名写在 struct 上、由编译器保证序列化结构。
//
// 约束：字段名与原 json! 完全一致（含 camelCase，用 serde rename 保留），
// 不改变对外 JSON 形态；改字段名会同步改这里，前端契约一眼可查。

/// 目录浏览响应（GET /api/fs）。
#[derive(Serialize)]
struct DirListResp {
    path: String,
    parent: Option<String>,
    dirs: Vec<String>,
    /// 文件与目录分开列：点文件直接填进发送框，不用手输路径
    files: Vec<String>,
    labels: HashMap<String, String>,
}

/// 通用错误响应（{"error": "..."}）。
#[derive(Serialize)]
struct ErrorResp {
    error: String,
}

/// 通用成功响应（{"ok": true}）。
#[derive(Serialize)]
struct OkResp {
    ok: bool,
}

/// 失败带错误（{"ok": false, "error": "..."}）。
#[derive(Serialize)]
struct OkErrorResp {
    ok: bool,
    error: String,
}

/// 配对不可用：自动判断局域网地址失败。
#[derive(Serialize)]
struct PairUnavailableResp {
    ok: bool,
    active: bool,
    reason: String,
}

/// 配对失败带原因（{"ok": false, "reason": "..."}）。
#[derive(Serialize)]
struct PairFailResp {
    ok: bool,
    reason: String,
}

/// 配对二维码已生成。
#[derive(Serialize)]
struct PairActiveResp {
    ok: bool,
    active: bool,
    addr: String,
    expires: i64,
    ttl: i64,
    remaining: i64,
    svg: String,
}

/// 配对未激活（{"ok": true, "active": false}）。
#[derive(Serialize)]
struct PairInactiveResp {
    ok: bool,
    active: bool,
}

/// 作废配对二维码的结果。
#[derive(Serialize)]
struct RevokeResp {
    ok: bool,
    revoked: bool,
}

/// 信任表状态（模式 + 已信任 + 待确认）。
#[derive(Serialize)]
struct TrustResp {
    mode: String,
    peers: Vec<TrustedPeer>,
    pending: Vec<TrustEvent>,
}

/// 带提示消息的成功响应（{"ok": true, "message": "..."}）。
#[derive(Serialize)]
struct MessageResp {
    ok: bool,
    message: String,
}

/// 管理页设置（GET /api/settings）。配对码属敏感配置，不返回。
#[derive(Serialize)]
struct SettingsResp {
    alias: String,
    #[serde(rename = "autoAccept")]
    auto_accept: bool,
    #[serde(rename = "trustMode")]
    trust_mode: String,
    destination: PathBuf,
    allow: Vec<PathBuf>,
    #[serde(rename = "logDays")]
    log_days: i64,
}

/// 写设置单独限流：管理页只监听局域网，避免被同网段反复刷配置。
struct RateLimit {
    /// 按「来源键」分桶：登录用来源 IP，其余用空串（等价原来的单一全局桶）。
    /// 以前是一份全局计数，任一主机每分钟刷 10 次登录就能让管理员一直 429（登录 DoS）。
    hits: Mutex<HashMap<String, Vec<i64>>>,
}

impl RateLimit {
    fn new() -> Self {
        Self {
            hits: Mutex::new(HashMap::new()),
        }
    }
    /// 全局桶（写设置/发送等，不区分来源）
    fn allow(&self) -> bool {
        self.allow_key("")
    }
    /// 按来源键限流：每键 60 秒内最多 10 次
    fn allow_key(&self, key: &str) -> bool {
        let now = now_secs();
        let mut map = self.hits.lock().unwrap_or_else(|e| e.into_inner());
        // 顺带清理过期键，避免被大量不同 IP 撑大内存
        map.retain(|_, v| {
            v.retain(|t| now - *t < 60);
            !v.is_empty()
        });
        let e = map.entry(key.to_string()).or_default();
        if e.len() >= 10 {
            return false;
        }
        e.push(now);
        true
    }
}

/// 管理页鉴权（v0.21.0）：改为「密码登录」——首次打开设置密码，之后凭密码登录，用会话 Cookie 维持。
/// 密码只存加盐哈希（identity/manage.pwd，0600），不落明文（规范 #3）。
/// 会话 id 存内存，进程重启后需重新登录（局域网工具可接受）。
pub struct WebAuth {
    pwd_path: PathBuf,
    /// 会话 id → 过期时间（Unix 秒）。之前只存 HashSet、永不过期：
    /// 一台机器上别的东西拿到 Cookie 就能一直用到重启 daemon。
    sessions: Mutex<HashMap<String, i64>>,
}

impl WebAuth {
    pub fn new(identity_dir: &Path) -> Self {
        WebAuth {
            pwd_path: identity_dir.join("manage.pwd"),
            sessions: Mutex::new(HashMap::new()),
        }
    }
    fn pwd_is_set(&self) -> bool {
        self.pwd_path.exists()
    }
    fn set_pwd(&self, pw: &str) -> io::Result<()> {
        let mut salt = [0u8; 16];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut salt)
            .map_err(|_| io::Error::other("生成盐失败"))?;
        let hash = hash_pwd(&salt, pw);
        if let Some(dir) = self.pwd_path.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(&self.pwd_path, format!("{}:{}", hex(&salt), hash))?;
        restrict_permissions(&self.pwd_path)?;
        Ok(())
    }
    fn verify(&self, pw: &str) -> bool {
        let Ok(s) = fs::read_to_string(&self.pwd_path) else {
            return false;
        };
        let Some((salt_hex, h)) = s.trim().split_once(':') else {
            return false;
        };
        let Some(salt) = unhex(salt_hex) else {
            return false;
        };
        hash_pwd(&salt, pw) == h
    }
    fn new_session(&self) -> String {
        /// 会话有效期：12 小时。局域网工具不需要「登录一次永久有效」。
        const SESSION_TTL_SECS: i64 = 12 * 3600;
        let mut b = [0u8; 32];
        let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b);
        let sid = hex(&b);
        if let Ok(mut g) = self.sessions.lock() {
            // 顺手清理过期会话，避免表无限增长
            let now = now_secs();
            g.retain(|_, exp| *exp > now);
            g.insert(sid.clone(), now + SESSION_TTL_SECS);
        }
        sid
    }

    /// 撤销一个会话（登出）。
    fn drop_session(&self, headers: &HashMap<String, String>) {
        let Some(v) = headers.get("cookie") else {
            return;
        };
        for part in v.split(';') {
            if let Some((k, val)) = part.split_once('=') {
                if k.trim() == "manage_session" {
                    if let Ok(mut g) = self.sessions.lock() {
                        g.remove(val.trim());
                    }
                }
            }
        }
    }
    fn session_valid(&self, headers: &HashMap<String, String>) -> bool {
        let Some(v) = headers.get("cookie") else {
            return false;
        };
        for part in v.split(';') {
            if let Some((k, val)) = part.split_once('=') {
                if k.trim() == "manage_session" {
                    if let Ok(mut g) = self.sessions.lock() {
                        let now = now_secs();
                        if let Some(exp) = g.get(val.trim()).copied() {
                            if exp > now {
                                return true;
                            }
                            g.remove(val.trim());
                        }
                    }
                }
            }
        }
        false
    }
}

/// 加盐 blake3 迭代 10000 次。局域网工具，够用又不慢（一次登录几十毫秒）。
fn hash_pwd(salt: &[u8], pw: &str) -> String {
    let mut h = blake3::Hasher::new();
    h.update(salt);
    h.update(pw.as_bytes());
    let mut out = h.finalize();
    for _ in 0..10_000 {
        let mut h2 = blake3::Hasher::new();
        h2.update(out.as_bytes());
        h2.update(salt);
        out = h2.finalize();
    }
    out.to_hex().to_string()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// 写接口只接受 JSON：跨源页面发 `application/json` 会先发预检，而本服务不返回任何
/// CORS 头，预检必然失败；`text/plain`/表单类型则属于「简单请求」能直接打进来。
fn json_content_type(headers: &HashMap<String, String>) -> bool {
    headers
        .get("content-type")
        .map(|v| {
            let v = v.trim().to_ascii_lowercase();
            v.starts_with("application/json")
        })
        .unwrap_or(false)
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    // 用 % 而不是 is_multiple_of：后者 1.87 才稳定，会把 MSRV 抬到 1.87
    if s.len() % 2 != 0 || !s.is_ascii() {
        return None;
    }
    // 按字节切：先确认整串 ASCII，`&s[i..i+2]` 才不会落在多字节字符中间 panic
    // （manage.pwd 被改坏成含中文时，登录线程曾会在这里 panic）。
    s.as_bytes()
        .chunks(2)
        .map(|c| {
            let hi = (c[0] as char).to_digit(16)?;
            let lo = (c[1] as char).to_digit(16)?;
            Some(((hi << 4) | lo) as u8)
        })
        .collect()
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// 取普通查询参数（已做 URL 解码）。只处理本页需要的键，不做通用 querystring 解析。
fn query_value(query: &str, key: &str) -> String {
    query
        .split('&')
        .find_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            if k == key {
                Some(url_decode(v))
            } else {
                None
            }
        })
        .unwrap_or_default()
}

/// 浏览器端的 encodeURIComponent 会把空格和中文都转成 %XX，这里还原。
fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(b) => {
                        out.push(b);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 目录浏览：给管理页的「浏览…」用。空路径列根：
/// - 配了 browse_roots 就只列这些目录（NAS 上不该让管理页翻到系统目录）；
/// - 没配时 Windows 列盘符（带卷标名），其它平台列 `/`。
/// 目录与文件分开返回：目录点进去继续翻，文件点一下填进发送框。
/// 各自截断 500 条，避免文件多的目录把目录本身挤没、或一次刷屏卡住页面。
/// v1.4.1：`/api/send` 的路径参数兼容两种写法 —— 新的 `paths: [...]` 数组
/// 与旧的单个 `path: "..."`；空白项直接丢掉，两者都空就交给上层报「没有要发送的路径」。
fn send_paths_from(v: &serde_json::Value) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(arr) = v.get("paths").and_then(|x| x.as_array()) {
        for item in arr {
            if let Some(s) = item.as_str() {
                let s = s.trim();
                if !s.is_empty() {
                    out.push(PathBuf::from(s));
                }
            }
        }
    }
    if out.is_empty() {
        if let Some(s) = v.get("path").and_then(|x| x.as_str()) {
            let s = s.trim();
            if !s.is_empty() {
                out.push(PathBuf::from(s));
            }
        }
    }
    out
}

fn list_dirs(path: &str, roots: &[PathBuf]) -> io::Result<DirListResp> {
    // 收一个 5000 的窗口再排序截 500：只收 500 的话，留下的是 readdir 顺序里的前 500
    // （等于随机子集），用户以前能看到的东西可能突然消失。
    const MAX_SCAN: usize = 5000;
    const MAX_ENTRIES: usize = 500;
    let mut dirs: Vec<String> = Vec::new();
    let mut files: Vec<String> = Vec::new();
    // 路径 → 显示名。前端优先用它，盘符也能显示成「D: 仓库」
    let mut labels: HashMap<String, String> = HashMap::new();
    let (cur, parent) = if path.trim().is_empty() {
        if !roots.is_empty() {
            for r in roots {
                if r.is_dir() {
                    let p = r.display().to_string();
                    if let Some(n) = r.file_name() {
                        labels.insert(p.clone(), n.to_string_lossy().to_string());
                    }
                    dirs.push(p);
                }
            }
        } else {
            #[cfg(windows)]
            {
                for letter in b'A'..=b'Z' {
                    let p = format!("{}:\\", letter as char);
                    if Path::new(&p).is_dir() {
                        // v0.13.3：盘符后带卷标名，用户不必逐个点开才知道是哪块盘
                        if let Some(label) = volume_label(&p) {
                            if !label.trim().is_empty() {
                                labels.insert(p.clone(), format!("{} {}", &p[..2], label.trim()));
                            }
                        }
                        dirs.push(p);
                    }
                }
            }
            #[cfg(not(windows))]
            {
                dirs.push("/".into());
            }
        }
        (String::new(), None)
    } else {
        let base = PathBuf::from(path);
        // 配了浏览根就限制在这一层内，避免管理页被当成任意文件系统浏览器
        if !roots.is_empty() && !within_roots(&base, roots) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "只能浏览配置里 browse_roots 列出的目录",
            ));
        }
        let parent = base.parent().map(|p| p.display().to_string());
        // 边读边截断：百万级目录若先全量收集再排序，几百 MB 的字符串能把 daemon 内存打爆，
        // 连带正在进行的传输一起挂。
        for entry in fs::read_dir(&base)? {
            // 合并计数：只判断两类都满的话，「只有文件」的百万级目录仍会走完所有 entry
            if dirs.len() + files.len() >= MAX_SCAN {
                break;
            }
            let entry = entry?;
            // 跟随符号链接会跳出用户当前所在的树；只认真正的目录项和文件
            let is_dir = match entry.file_type() {
                Ok(t) if t.is_dir() => true,
                Ok(t) if t.is_file() => false,
                _ => continue,
            };
            // v0.13.6：隐藏项不列。管理页是给用户选发送路径的，不是文件管理器
            if is_hidden_entry(&entry.path()) {
                continue;
            }
            let p = entry.path().display().to_string();
            if is_dir {
                if dirs.len() < MAX_SCAN {
                    dirs.push(p)
                }
            } else if files.len() < MAX_SCAN {
                files.push(p)
            }
        }
        (base.display().to_string(), parent)
    };
    dirs.sort_by_key(|a| a.to_lowercase());
    files.sort_by_key(|a| a.to_lowercase());
    // 上限只是防止一次返回几万条把页面卡死；两类各自留额，互不挤占
    dirs.truncate(MAX_ENTRIES);
    files.truncate(MAX_ENTRIES);
    Ok(DirListResp {
        path: cur,
        parent,
        dirs,
        files,
        labels,
    })
}

/// 判断 path 是否落在任意一个浏览根内。规范化后再比，避免 `..` 跳出白名单。
fn within_roots(path: &Path, roots: &[PathBuf]) -> bool {
    let p = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    roots.iter().any(|r| {
        let r = r.canonicalize().unwrap_or_else(|_| r.clone());
        p == r || p.starts_with(&r)
    })
}

/// v0.13.6：隐藏项不进浏览列表（目录和文件一视同仁）。
/// Unix 看名字前缀；Windows 再看隐藏属性——`System Volume Information` 这类没有点前缀，只能靠属性识别。
fn is_hidden_entry(path: &Path) -> bool {
    if let Some(name) = path.file_name() {
        if name.to_string_lossy().starts_with('.') {
            return true;
        }
    }
    #[cfg(windows)]
    {
        if let Some(attrs) = file_attributes(path) {
            return attrs & 0x2 != 0; // FILE_ATTRIBUTE_HIDDEN
        }
    }
    false
}

#[cfg(windows)]
fn file_attributes(path: &Path) -> Option<u32> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileAttributesW(name: *const u16) -> u32;
    }
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let a = unsafe { GetFileAttributesW(wide.as_ptr()) };
    // INVALID_FILE_ATTRIBUTES = u32::MAX
    if a == u32::MAX {
        None
    } else {
        Some(a)
    }
}

/// 取 Windows 盘符的卷标名；取不到（未格式化、无权限）就返回 None，不影响目录列表。
#[cfg(windows)]
fn volume_label(root: &str) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetVolumeInformationW(
            root: *const u16,
            name: *mut u16,
            name_len: u32,
            serial: *mut u32,
            max_component: *mut u32,
            flags: *mut u32,
            fs_name: *mut u16,
            fs_name_len: u32,
        ) -> i32;
    }
    let wide: Vec<u16> = std::ffi::OsStr::new(root)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut buf = [0u16; 128];
    let ok = unsafe {
        GetVolumeInformationW(
            wide.as_ptr(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        )
    };
    if ok == 0 {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    if end == 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..end]))
}

pub fn serve(
    state: Arc<DaemonState>,
    addr: &str,
    fingerprint: String,
    auth: Arc<WebAuth>,
) -> io::Result<()> {
    let listener = TcpListener::bind(addr)?;
    let limit = Arc::new(RateLimit::new());
    // 登录单独限流：与写设置/发送分开计数，避免爆破登录把正常操作也一起限死。
    let auth_limit = Arc::new(RateLimit::new());
    // 并发连接上限：每连接一线程，未鉴权即可建连，必须设上限防止线程/内存被耗尽。
    const MAX_CONN: usize = 128;
    let active = Arc::new(AtomicUsize::new(0));
    for incoming in listener.incoming() {
        match incoming {
            Ok(stream) => {
                if active.fetch_add(1, AtomicOrdering::Relaxed) >= MAX_CONN {
                    active.fetch_sub(1, AtomicOrdering::Relaxed);
                    // 超限直接丢弃这条连接（不发响应），把资源留给已有连接
                    drop(stream);
                    state.log("warn", "管理页并发连接超限，已丢弃新连接");
                    continue;
                }
                let st = state.clone();
                let fp = fingerprint.clone();
                let lim = limit.clone();
                let alim = auth_limit.clone();
                let au = auth.clone();
                let act = active.clone();
                // Drop guard 递减计数：handler panic 时也不会让计数永久偏高，
                // 否则攒满 MAX_CONN 次 panic 后管理页再也接不了连接。
                struct ConnGuard(Arc<AtomicUsize>);
                impl Drop for ConnGuard {
                    fn drop(&mut self) {
                        self.0.fetch_sub(1, AtomicOrdering::Relaxed);
                    }
                }
                let guard = ConnGuard(act);
                let spawned = thread::Builder::new().spawn(move || {
                    let _g = guard;
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        handle(stream, &st, &fp, &lim, &alim, &au)
                    }));
                    match outcome {
                        Ok(Err(e)) => st.log("warn", &format!("管理页连接异常: {e}")),
                        Err(_) => st.log("warn", "管理页连接处理 panic（已回收计数）"),
                        Ok(Ok(())) => {}
                    }
                });
                // 线程起不来时闭包被丢弃，ConnGuard 随之析构，计数自动回落
                let _ = spawned;
            }
            Err(e) => {
                // 持续错误（fd 耗尽等）时必须退避，否则热循环 100% CPU + 日志风暴刷满盘
                state.log("warn", &format!("管理页 accept 失败: {e}"));
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        }
    }
    Ok(())
}

fn handle(
    mut stream: TcpStream,
    state: &Arc<DaemonState>,
    fingerprint: &str,
    limit: &RateLimit,
    auth_limit: &RateLimit,
    auth: &WebAuth,
) -> io::Result<()> {
    // 请求整体限时：未鉴权即可建连，无读超时的话 slowloris（只建连不发完请求）能把线程池占死。
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(15)));
    let mut reader = BufReader::new(stream.try_clone()?);
    // 请求行/头部限长：必须「边读边限」，不能先 read_line 读完再判长度——
    // 一条不带换行的超长行会把内存吃到 OOM。这里用 take 截断到上限，超了直接 400。
    const MAX_HEADER_BYTES: usize = 16 * 1024;
    let first = {
        let mut limited = (&mut reader).take(MAX_HEADER_BYTES as u64 + 1);
        let mut buf = Vec::new();
        limited.read_until(b'\n', &mut buf)?;
        String::from_utf8_lossy(&buf).to_string()
    };
    if first.is_empty() {
        return Ok(());
    }
    if first.len() > MAX_HEADER_BYTES || !first.ends_with('\n') {
        return write_response(
            &mut stream,
            400,
            "text/plain",
            &b"request line too long\n"[..],
            None,
        );
    }
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target.clone(), String::new()),
    };

    let mut headers: HashMap<String, String> = HashMap::new();
    let mut header_bytes = 0usize;
    loop {
        let line = {
            let mut limited = (&mut reader).take((MAX_HEADER_BYTES + 1) as u64);
            let mut buf = Vec::new();
            limited.read_until(b'\n', &mut buf)?;
            String::from_utf8_lossy(&buf).to_string()
        };
        if line.is_empty() || line == "\r\n" || line == "\n" {
            break;
        }
        header_bytes += line.len();
        if header_bytes > MAX_HEADER_BYTES || headers.len() > 100 || !line.ends_with('\n') {
            return write_response(
                &mut stream,
                400,
                "text/plain",
                &b"headers too large\n"[..],
                None,
            );
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let len = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; len.min(64 * 1024)];
    if !body.is_empty() {
        reader.read_exact(&mut body)?;
    }

    // 设置密码 / 登录：两个不需要既有会话的入口
    if method == "POST" && path == "/api/setup" {
        // 首启密码必须由本人在本机设置：管理页绑定 0.0.0.0，同网段谁先访问谁就能占位。
        // peer_addr 取不到就按非本机处理（fail closed）。
        let peer = stream.peer_addr().ok();
        return handle_setup(stream, state, auth, &body, peer, &headers);
    }
    if method == "POST" && path == "/api/login" {
        // 登录限流按来源 IP 分桶，单个来源刷爆不影响其他管理员登录
        let peer_key = stream
            .peer_addr()
            .map(|a| a.ip().to_string())
            .unwrap_or_default();
        return handle_login(stream, state, auth, auth_limit, &body, &peer_key);
    }

    // 登出必须先于鉴权分支：它本身要读 Cookie 找到会话。GET 也接受，方便页面直接跳转。
    if path == "/api/logout" {
        auth.drop_session(&headers);
        return write_response(
            &mut stream,
            200,
            "application/json",
            b"{\"ok\":true}".as_slice(),
            Some("manage_session=; Path=/; Max-Age=0; HttpOnly; SameSite=Strict"),
        );
    }

    let authed = auth.session_valid(&headers);
    let (code, ctype, payload): (u16, &'static str, Vec<u8>) = if path == "/api/health" {
        // 健康检查保持匿名：运维探针和脚本都靠它判活
        (200, "text/plain", b"ok".to_vec())
    } else if (path == "/" || path == "/index.html") && method == "GET" {
        if !auth.pwd_is_set() {
            (200, "text/html", SETUP_PAGE.as_bytes().to_vec())
        } else if !authed {
            (200, "text/html", LOGIN_PAGE.as_bytes().to_vec())
        } else {
            (200, "text/html", PAGE.as_bytes().to_vec())
        }
    } else if authed {
        // CSRF 兜底：Cookie 是 SameSite=Strict，但「同站」不等于「同源」——
        // NAS 上另一个端口（别的应用/被攻破的容器）算同站，它可以用 text/plain 发
        // 简单请求绕过预检，借管理员浏览器调 /api/send 把任意可读文件发出去。
        // 所有写接口一律要求 application/json（跨源发这个类型必触发预检，而我们不返回 CORS 头）。
        if method != "GET" && !json_content_type(&headers) {
            (
                415,
                "text/plain",
                "415 只接受 application/json 请求\n".as_bytes().to_vec(),
            )
        } else {
            route(state, &method, &path, &query, &body, fingerprint, limit)
        }
    } else {
        (
            401,
            "text/plain",
            "401 未授权：请先打开管理页并用密码登录\n"
                .as_bytes()
                .to_vec(),
        )
    };
    state.log("debug", &format!("管理页 {method} {path} -> {code}"));
    write_response(&mut stream, code, ctype, &payload, None)
}

/// 首启设置密码：只接受来自 127.0.0.1 / ::1 的连接，且仅当尚未设置时可调用。
/// 成功即建立会话；设完密码后这个入口自动关闭（由 pwd_is_set 分支保证）。
fn handle_setup(
    mut stream: TcpStream,
    state: &Arc<DaemonState>,
    auth: &WebAuth,
    body: &[u8],
    peer: Option<SocketAddr>,
    headers: &HashMap<String, String>,
) -> io::Result<()> {
    // 反向代理会把远程请求伪装成 127.0.0.1，让下面的 loopback 检查失效。
    // 代理通常带 X-Forwarded-For / X-Real-IP / Via / Forwarded 之一；出现即拒绝 setup，
    // 要求用户直连本机设置密码。这挡不住伪造请求头的攻击者，但能挡住「无意中反代」。
    if headers.keys().any(|k| {
        matches!(
            k.to_ascii_lowercase().as_str(),
            "x-forwarded-for" | "x-real-ip" | "via" | "forwarded"
        )
    }) {
        return write_response(
            &mut stream,
            403,
            "application/json",
            r#"{"ok":false,"reason":"检测到代理转发头，请在 NAS 本机直连管理页设置密码（不要走反向代理）"}"#.as_bytes(),
            None,
        );
    }
    if !peer.is_some_and(peer_is_local) {
        return write_response(
            &mut stream,
            403,
            "application/json",
            r#"{"ok":false,"reason":"仅允许本机设置管理密码"}"#.as_bytes(),
            None,
        );
    }
    if auth.pwd_is_set() {
        return write_response(
            &mut stream,
            409,
            "application/json",
            r#"{"ok":false,"reason":"已设置过密码"}"#.as_bytes(),
            None,
        );
    }
    let pw = extract_password(body);
    if pw.trim().len() < 8 {
        return write_response(
            &mut stream,
            400,
            "application/json",
            r#"{"ok":false,"reason":"密码至少 8 位"}"#.as_bytes(),
            None,
        );
    }
    auth.set_pwd(&pw)?;
    let sid = auth.new_session();
    let cookie = format!("manage_session={sid}; Path=/; HttpOnly; SameSite=Strict");
    state.log("info", "管理页已设置密码");
    write_response(
        &mut stream,
        200,
        "application/json",
        r#"{"ok":true}"#.as_bytes(),
        Some(&cookie),
    )
}

/// 只认本机回环地址：127.0.0.1 / ::1。不把 127.0.0.0/8 整个段或网卡地址算本机。
fn peer_is_local(addr: SocketAddr) -> bool {
    match addr {
        SocketAddr::V4(v4) => *v4.ip() == Ipv4Addr::LOCALHOST,
        SocketAddr::V6(v6) => *v6.ip() == Ipv6Addr::LOCALHOST,
    }
}

/// 登录：校验密码，成功建立会话。
fn handle_login(
    mut stream: TcpStream,
    state: &Arc<DaemonState>,
    auth: &WebAuth,
    limit: &RateLimit,
    body: &[u8],
    peer_key: &str,
) -> io::Result<()> {
    // 登录限流：密码爆破的第一道闸。按来源 IP 限速（10 次/分钟），超限直接 429。
    if !limit.allow_key(peer_key) {
        state.log("warn", "管理页登录被限流");
        return write_response(
            &mut stream,
            429,
            "application/json",
            r#"{"ok":false,"reason":"尝试过于频繁，请稍后再试"}"#.as_bytes(),
            None,
        );
    }
    if !auth.pwd_is_set() {
        return write_response(
            &mut stream,
            400,
            "application/json",
            r#"{"ok":false,"reason":"尚未设置密码"}"#.as_bytes(),
            None,
        );
    }
    let pw = extract_password(body);
    if auth.verify(&pw) {
        let sid = auth.new_session();
        let cookie = format!("manage_session={sid}; Path=/; HttpOnly; SameSite=Strict");
        write_response(
            &mut stream,
            200,
            "application/json",
            r#"{"ok":true}"#.as_bytes(),
            Some(&cookie),
        )
    } else {
        state.log("warn", "管理页登录失败");
        write_response(
            &mut stream,
            401,
            "application/json",
            r#"{"ok":false,"reason":"密码不正确"}"#.as_bytes(),
            None,
        )
    }
}

/// 从请求体解析密码：前端发 JSON {"password":"..."}；容错也接受表单 password=xxx。
fn extract_password(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(text.trim()) {
        if let Some(p) = v.get("password").and_then(|x| x.as_str()) {
            return p.to_string();
        }
    }
    for kv in text.split('&') {
        if let Some((k, val)) = kv.split_once('=') {
            if k == "password" {
                return val.to_string();
            }
        }
    }
    String::new()
}

fn write_response(
    stream: &mut TcpStream,
    code: u16,
    ctype: &str,
    payload: &[u8],
    set_cookie: Option<&str>,
) -> io::Result<()> {
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        409 => "Conflict",
        429 => "Too Many Requests",
        _ => "Not Found",
    };
    let mut head = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {ctype}; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\n",
        payload.len()
    );
    // 安全响应头：管理页监听 0.0.0.0，同网段任何人都能打开登录页。
    // 当前页面全部数据都过 esc()/textContent，没有可利用的 XSS，但 CSP 是「将来有人写错」时的
    // 最后一道闸——现在没有洞正是加它的最好时机。页面用内联脚本与内联样式，unsafe-inline 免不了，
    // 但 default-src 'none' 仍能挡住外连、框架嵌套与 base 劫持。
    head.push_str("Content-Security-Policy: default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'\r\n");
    head.push_str("X-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\n");
    if let Some(c) = set_cookie {
        head.push_str(&format!("Set-Cookie: {c}\r\n"));
    }
    head.push_str("Connection: close\r\n\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(payload)?;
    stream.flush()
}

fn json<T: Serialize>(v: &T) -> (u16, &'static str, Vec<u8>) {
    (
        200,
        "application/json",
        serde_json::to_vec(v).unwrap_or_else(|_| b"{}".to_vec()),
    )
}

fn route(
    state: &Arc<DaemonState>,
    method: &str,
    path: &str,
    query: &str,
    body: &[u8],
    fingerprint: &str,
    limit: &RateLimit,
) -> (u16, &'static str, Vec<u8>) {
    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => (200, "text/html", PAGE.as_bytes().to_vec()),
        ("GET", "/api/health") => (200, "text/plain", b"ok".to_vec()),
        ("GET", "/api/status") => {
            let cfg = state.config.lock().unwrap_or_else(|e| e.into_inner());
            let s = Status {
                version: env!("CARGO_PKG_VERSION"),
                alias: cfg.alias.clone(),
                listen: cfg.listen.clone(),
                uptime_secs: now_secs() - state.started_at,
                fingerprint: fingerprint.into(),
                auto_accept: cfg.auto_accept,
                current: state
                    .current
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                    .and_then(|c| serde_json::to_value(c).ok()),
                peers: state.visible_peers(),
            };
            json(&s)
        }
        ("GET", "/api/history") => json(&state.recent_history()),
        // 管理页「刷新设备」用：后台发现线程一直在听，这里等一个广播周期再返回最新列表。
        // 不在这里自己 bind 端口——两个 socket 抢同一个 UDP 端口时包只会流向其中一个，
        // 反而可能让常驻监听漏掉公告（v0.13.1 起改为等待后台线程收齐）。
        ("GET", "/api/discover") => {
            // 对端广播间隔 5 秒，等 5.5 秒保证覆盖一整轮；但每次刷新都真睡 5.5 秒，
            // 登录后连点几次就能把 128 条连接线程吃光（管理页整体不可用）。
            // 做法：结果缓存 5 秒 + 单飞（同一时刻只有一条请求真正等，其余轮询缓存）。
            const TTL_MS: u128 = 5000;
            let now_ms = || {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0)
            };
            let fresh = |c: &Option<(u128, Vec<PeerInfo>)>| -> Option<Vec<PeerInfo>> {
                match c {
                    Some((at, peers)) if now_ms().saturating_sub(*at) < TTL_MS => {
                        Some(peers.clone())
                    }
                    _ => None,
                }
            };
            if let Some(peers) = fresh(
                &state
                    .discover_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()),
            ) {
                return json(&peers);
            }
            // 单飞标记：拿不到就说明别的请求正在等广播，轮询缓存最多 6 秒
            let leader = {
                let mut busy = state
                    .discover_busy
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if *busy {
                    false
                } else {
                    *busy = true;
                    true
                }
            };
            if !leader {
                for _ in 0..60 {
                    thread::sleep(std::time::Duration::from_millis(100));
                    if let Some(peers) = fresh(
                        &state
                            .discover_cache
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()),
                    ) {
                        return json(&peers);
                    }
                }
                // 领头的那条还没等到结果（极少见）：直接给当前已知列表，不再占线程
                return json(&state.visible_peers());
            }
            thread::sleep(std::time::Duration::from_millis(5500));
            let peers = state.visible_peers();
            *state
                .discover_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some((now_ms(), peers.clone()));
            *state
                .discover_busy
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = false;
            json(&peers)
        }
        // 目录浏览：管理页「浏览…」用，目录与文件分开列
        ("GET", "/api/fs") => {
            let want = query_value(query, "path");
            // 浏览根是配置项，每次请求读一次：改配置重启后立即生效，不必缓存
            let roots = state
                .config
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .browse_roots
                .clone();
            match list_dirs(&want, &roots) {
                Ok(v) => json(&v),
                Err(e) => json(&ErrorResp {
                    error: e.to_string(),
                }),
            }
        }
        // 最近一次发送任务；没有任务时返回 null（不是空对象），页面据此隐藏进度区
        ("GET", "/api/send/status") => {
            let job = state
                .send_job
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            json(&job)
        }
        ("POST", "/api/send") => {
            if !limit.allow() {
                return (429, "text/plain", b"too many requests".to_vec());
            }
            let v: serde_json::Value = match serde_json::from_slice(body) {
                Ok(v) => v,
                Err(_) => return (400, "text/plain", b"bad json".to_vec()),
            };
            let to = v
                .get("to")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            // v1.4.1：支持一次发多个路径（桌面端把拖入的文件/目录合成一批）。
            // 新页面传 `paths` 数组；老脚本只传单个 `path`，两者都收，语义一致。
            let paths = send_paths_from(&v);
            // 安全闸：/api/send 不能变成「发送任意本机文件」的通道。
            //   1) 源路径若配了 browse_roots 就必须在里面；
            //   2) 无论有没有配 browse_roots，都绝不允许发送本应用的敏感目录——
            //      identity_dir（私钥/manage.pwd/信任表）、config.toml 所在的数据目录
            //      （含明文 pair_code）、queue_dir（含 pair_code）、log_dir（含审计日志）。
            // 之前只挡了 identity_dir，默认 browse_roots 为空时其余敏感文件仍可被外发，
            // 等于把「谁能连我」的凭据送到对端。
            {
                let (roots, mut denied) = {
                    let cfg = state.config.lock().unwrap_or_else(|e| e.into_inner());
                    let mut d = vec![
                        cfg.identity_dir.clone(),
                        cfg.queue_dir.clone(),
                        cfg.log_dir.clone(),
                    ];
                    // 相对路径（如 README 里的 `tc daemon --config config.toml`）parent 是空串，
                    // 而 `starts_with("")` 对任何路径都为真 —— 会把所有发送都判成敏感目录。
                    if let Some(parent) = state.config_path.parent() {
                        if !parent.as_os_str().is_empty() {
                            d.push(parent.to_path_buf());
                        }
                    }
                    // 配置文件名本身也要挡：相对路径启动时没有父目录可挡，
                    // 而 config.toml 里有明文 pair_code。
                    d.push(state.config_path.clone());
                    (cfg.browse_roots.clone(), d)
                };
                // 统一 canonical，避免 ../ 或符号链接绕过；canonical 失败就保留原样再比
                let denied: Vec<std::path::PathBuf> = denied
                    .drain(..)
                    .map(|d| d.canonicalize().unwrap_or(d))
                    .collect();
                for p in &paths {
                    let canon = p.canonicalize().unwrap_or_else(|_| p.clone());
                    // 双向判断：只挡「在敏感目录里」不够，发它的上级目录会把 identity.key、
                    // manage.pwd、config.toml 一起递归打包出去。两个方向都算命中。
                    if denied
                        .iter()
                        .any(|d| canon.starts_with(d) || d.starts_with(&canon))
                    {
                        return (
                            403,
                            "text/plain",
                            b"forbidden: sensitive app dir is not sendable\n".to_vec(),
                        );
                    }
                    if !roots.is_empty() && !within_roots(p, &roots) {
                        return (
                            403,
                            "text/plain",
                            b"forbidden: path outside browse_roots\n".to_vec(),
                        );
                    }
                }
            }
            let path = match paths.len() {
                0 => String::new(),
                1 => paths[0].display().to_string(),
                n => format!("{n} 个路径"),
            };
            let fp = v
                .get("fp")
                .and_then(|x| x.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            // 配对码只在用户显式填写时才用；不落盘、不回显
            let pair = v
                .get("pairCode")
                .and_then(|x| x.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            // 强制重传（v0.12）：忽略接收端已有文件，本次全部重传
            let force = v.get("force").and_then(|x| x.as_bool()).unwrap_or(false);
            let req = crate::sendjob::SendRequest {
                to: to.clone(),
                fingerprint: fp,
                paths,
                pair_code: pair,
                force,
            };
            match crate::sendjob::start(state.clone(), req) {
                Ok(()) => {
                    // 路径与目标都记进日志：事后要能回答「管理页把什么发给了谁」
                    state.log(
                        "info",
                        &format!("管理页发起发送 目标={to} 路径={path} 强制重传={force}"),
                    );
                    json(&OkResp { ok: true })
                }
                Err(e) => (
                    400,
                    "application/json",
                    serde_json::to_vec(&OkErrorResp {
                        ok: false,
                        error: e.to_string(),
                    })
                    .unwrap_or_else(|_| b"{\"ok\":false}".to_vec()),
                ),
            }
        }
        // v0.20 配对二维码：GET 查看当前有效码，POST 生成新码（旧码立即失效）。
        // 地址以页面传入的为准（多网卡/NAS 多网口时自动判断可能挑错网卡）。
        ("GET", "/api/pair") | ("POST", "/api/pair") => {
            if method == "POST" && !limit.allow() {
                return (429, "text/plain", b"too many requests".to_vec());
            }
            let (listen, alias) = {
                let cfg = state.config.lock().unwrap_or_else(|e| e.into_inner());
                (cfg.listen.clone(), cfg.alias.clone())
            };
            let port = listen
                .rsplit(':')
                .next()
                .map(|s| s.to_string())
                .unwrap_or_else(|| crate::discover::DISCOVERY_PORT.to_string());
            let given = if method == "POST" {
                serde_json::from_slice::<serde_json::Value>(body)
                    .ok()
                    .and_then(|v| {
                        v.get("addr")
                            .and_then(|x| x.as_str())
                            .map(|s| s.trim().to_string())
                    })
                    .unwrap_or_default()
            } else {
                query_value(query, "addr").trim().to_string()
            };
            let addr = if !given.is_empty() {
                given
            } else {
                // 自动判断失败时宁可报错让人手填，也不能把 127.0.0.1 或猜测的地址写进二维码
                match crate::pair::local_lan_addr() {
                    Some(ip) => format!("{ip}:{port}"),
                    None => String::new(),
                }
            };
            if addr.is_empty() {
                return json(&PairUnavailableResp {
                    ok: false,
                    active: false,
                    reason: "无法自动判断本机局域网地址，请在上方手填（例如 192.168.1.23:28718）"
                        .to_string(),
                });
            }
            let token = if method == "POST" {
                match state.pair.issue() {
                    Ok(t) => Some(t),
                    Err(e) => {
                        state.log("error", &format!("生成配对令牌失败: {e}"));
                        return (
                            500,
                            "application/json",
                            serde_json::to_vec(&PairFailResp {
                                ok: false,
                                reason: e.to_string(),
                            })
                            .unwrap_or_else(|_| b"{}".to_vec()),
                        );
                    }
                }
            } else {
                state.pair.active()
            };
            match token {
                Some(t) => {
                    let payload = crate::pair::PairPayload {
                        addr: addr.clone(),
                        fp: fingerprint.to_string(),
                        code: t.token.clone(),
                        exp: t.expires,
                        name: alias,
                    };
                    match crate::pair::qr_svg(&payload.encode(), 224) {
                        Ok(svg) => {
                            if method == "POST" {
                                // 只记地址与有效期，令牌本身绝不入日志
                                state.log(
                                    "info",
                                    &format!("已生成配对二维码：{addr}，{} 秒内有效", t.ttl),
                                );
                            }
                            json(&PairActiveResp {
                                ok: true,
                                active: true,
                                addr,
                                expires: t.expires,
                                ttl: t.ttl,
                                remaining: (t.expires - now_secs()).max(0),
                                svg,
                            })
                        }
                        Err(e) => {
                            state.log("error", &format!("渲染配对二维码失败: {e}"));
                            (
                                500,
                                "application/json",
                                serde_json::to_vec(&PairFailResp {
                                    ok: false,
                                    reason: e.to_string(),
                                })
                                .unwrap_or_else(|_| b"{}".to_vec()),
                            )
                        }
                    }
                }
                None => json(&PairInactiveResp {
                    ok: true,
                    active: false,
                }),
            }
        }
        ("POST", "/api/pair/revoke") => {
            let revoked = state.pair.revoke();
            state.log("info", "管理页作废了配对二维码");
            json(&RevokeResp { ok: true, revoked })
        }
        ("GET", "/api/trust") => {
            let mode = state
                .config
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .trust_mode
                .clone();
            // 读文件失败时不能把整页拖成 500：返回空表并留日志，用户至少还能看到模式
            let peers = match state.trust.list() {
                Ok(p) => p,
                Err(e) => {
                    state.log("warn", &format!("读取信任表失败: {e}"));
                    Vec::new()
                }
            };
            let pending = state.trust.pending().unwrap_or_default();
            json(&TrustResp {
                mode,
                peers,
                pending,
            })
        }
        ("POST", "/api/trust") => {
            if !limit.allow() {
                return (429, "text/plain", b"too many requests".to_vec());
            }
            let v: serde_json::Value = match serde_json::from_slice(body) {
                Ok(v) => v,
                Err(_) => return (400, "text/plain", b"bad json".to_vec()),
            };
            let action = v.get("action").and_then(|x| x.as_str()).unwrap_or("");
            let fp = v.get("fp").and_then(|x| x.as_str()).unwrap_or("");
            let alias = v.get("alias").and_then(|x| x.as_str()).unwrap_or("");
            let short: String = fp.chars().take(12).collect();
            let result = match action {
                "approve" => state
                    .trust
                    .approve(fp, alias, "", "", "manual")
                    .map(|_| format!("已批准 {short}")),
                "revoke" => state.trust.revoke(fp, "manual", "管理页撤销").map(|ok| {
                    if ok {
                        format!("已撤销 {short}")
                    } else {
                        format!("{short} 不在信任表")
                    }
                }),
                "rename" => state.trust.rename(fp, alias).map(|ok| {
                    if ok {
                        format!("已改名 {short}")
                    } else {
                        format!("{short} 不在信任表")
                    }
                }),
                _ => return (400, "text/plain", b"unknown action".to_vec()),
            };
            match result {
                Ok(message) => {
                    state.log("info", &format!("管理页信任操作: {message}"));
                    json(&MessageResp { ok: true, message })
                }
                Err(e) => {
                    // 指纹格式错误、磁盘不可写都会走到这里，要把原因回给页面而不是只说失败
                    state.log(
                        "warn",
                        &format!("管理页信任操作失败 action={action} fp={short}: {e}"),
                    );
                    (
                        400,
                        "application/json",
                        serde_json::to_vec(&OkErrorResp {
                            ok: false,
                            error: e.to_string(),
                        })
                        .unwrap_or_else(|_| b"{\"ok\":false}".to_vec()),
                    )
                }
            }
        }
        ("GET", "/api/logs") => {
            let lines: Vec<(i64, String, String)> = state.recent_logs();
            json(&lines)
        }
        ("GET", "/api/settings") => {
            // 配对码属于敏感配置，管理页一律不返回
            let cfg = state.config.lock().unwrap_or_else(|e| e.into_inner());
            json(&SettingsResp {
                alias: cfg.alias.clone(),
                auto_accept: cfg.auto_accept,
                trust_mode: cfg.trust_mode.clone(),
                destination: cfg.destination.clone(),
                allow: cfg.allow.clone(),
                log_days: cfg.log_days,
            })
        }
        ("POST", "/api/settings") => {
            if !limit.allow() {
                return (429, "text/plain", b"too many requests".to_vec());
            }
            let v: serde_json::Value = match serde_json::from_slice(body) {
                Ok(v) => v,
                Err(_) => return (400, "text/plain", b"bad json".to_vec()),
            };
            // 落盘顺序必须等于修改顺序，所以 config_save 锁要从「改内存」之前就拿着，
            // 一直到写完盘才放。否则两个重叠的 POST 可能 A 先改内存、B 后改并先落盘，
            // 然后 A 再把自己的旧快照写上去 —— B 的修改被静默回退。
            // 期间只持有 config 锁极短一段（改内存+克隆），不持锁做磁盘 IO，
            // 所以状态页/发送/信任这些只读配置的请求不会被慢盘堵住。
            let _save = state.config_save.lock().unwrap_or_else(|e| e.into_inner());
            let (snapshot, previous, mode_change) = {
                let mut cfg = state.config.lock().unwrap_or_else(|e| e.into_inner());
                // 留一份改前副本：落盘失败要回滚，否则内存是新的、磁盘是旧的，
                // 界面显示已生效、重启又变回去，而且 trust_mode 变更会绕过 warn 审计。
                let previous = cfg.clone();
                let mut mode_change: Option<(String, String)> = None;
                if let Some(a) = v.get("alias").and_then(|x| x.as_str()) {
                    cfg.alias = a.trim().chars().take(64).collect();
                }
                if let Some(a) = v.get("autoAccept").and_then(|x| x.as_bool()) {
                    cfg.auto_accept = a;
                }
                // 从 open 切回 closed 由这里负责留痕；非法值直接忽略，避免写进配置后启动报错
                if let Some(m) = v.get("trustMode").and_then(|x| x.as_str()) {
                    let m = m.trim().to_ascii_lowercase();
                    if (m == "closed" || m == "open") && m != cfg.trust_mode {
                        mode_change = Some((cfg.trust_mode.clone(), m.clone()));
                        cfg.trust_mode = m;
                    }
                }
                (cfg.clone(), previous, mode_change)
            };
            if let Err(e) = snapshot.save(&state.config_path) {
                // 回滚内存，让「内存状态」与「磁盘状态」始终一致
                {
                    let mut cfg = state.config.lock().unwrap_or_else(|e| e.into_inner());
                    *cfg = previous;
                }
                state.log("error", &format!("保存配置失败（已回滚内存）: {e}"));
                return (500, "text/plain", b"save failed".to_vec());
            }
            if let Some((from, to)) = mode_change {
                // 热更新运行中的门禁：只改配置不重建 gate 的话，页面显示已切 closed、
                // 实际接收仍按启动时的 open 放行（fail-open，等于安全开关空转）。
                if let Some(gate) = state
                    .gate
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                    .cloned()
                {
                    gate.set_mode(crate::session::TrustMode::parse(&to));
                }
                // open 等于临时放开落盘入口，必须留 warn 级日志，事后能查出谁在什么时候切的。
                // 放在落盘成功之后：没写进磁盘的切换不该被记成「已发生」。
                state.log(
                    "warn",
                    &format!("信任模式由 {from} 切到 {to}（管理页设置）"),
                );
            }
            state.log("info", "管理页更新了设置");
            (200, "application/json", b"{\"ok\":true}".to_vec())
        }
        _ => (404, "text/plain", b"not found".to_vec()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Config;

    fn fixture(name: &str) -> (Arc<DaemonState>, RateLimit) {
        let dir = std::env::temp_dir().join(format!("tc-web-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = Config::default();
        cfg.alias = "验收设备".into();
        cfg.destination = dir.join("received");
        cfg.identity_dir = dir.join("identity");
        cfg.log_dir = dir.join("logs");
        cfg.queue_dir = dir.join("queue");
        cfg.allow = vec![dir.join("received")];
        cfg.pair_code = Some("secret123".into());
        (
            Arc::new(DaemonState::new(cfg, dir.join("config.toml")).unwrap()),
            RateLimit::new(),
        )
    }

    /// 测试基本不关心查询串：统一走这个包装，避免每个用例都多传一个空参数
    fn call(
        st: &Arc<DaemonState>,
        method: &str,
        path: &str,
        body: &[u8],
        fp: &str,
        lim: &RateLimit,
    ) -> (u16, &'static str, Vec<u8>) {
        route(st, method, path, "", body, fp, lim)
    }

    /// 敏感目录的「父目录」也必须拒绝：只挡「在敏感目录里面」的话，发它的上级目录
    /// 会把 identity.key / manage.pwd / config.toml 一起递归打包出去。
    #[test]
    fn send_rejects_parent_of_sensitive_dirs() {
        let (st, lim) = fixture("send-parent");
        // 把身份目录挪到 fixture 外面：这样「身份目录的上级」不是配置上级，
        // 只能靠双向判断挡住
        let outside = std::env::temp_dir().join(format!("tc-web-outside-{}", std::process::id()));
        std::fs::create_dir_all(&outside.join("identity")).unwrap();
        {
            let mut cfg = st.config.lock().unwrap_or_else(|e| e.into_inner());
            cfg.identity_dir = outside.join("identity");
        }
        std::fs::write(outside.join("identity").join("identity.key"), b"secret").unwrap();
        // 直接发身份目录本身：原有 starts_with 分支就该拦
        let body_self = format!(
            r#"{{"to":"127.0.0.1:53318","paths":["{}"]}}"#,
            outside.join("identity").display()
        );
        let (code, _, _) = call(
            &st,
            "POST",
            "/api/send",
            body_self.as_bytes(),
            "fp-abc",
            &lim,
        );
        assert_eq!(code, 403, "身份目录本身必须拒绝");
        // 发它的上级：内容会被整棵递归打包出去，必须同样拒绝
        let body_parent = format!(
            r#"{{"to":"127.0.0.1:53318","paths":["{}"]}}"#,
            outside.display()
        );
        let (code, _, _) = call(
            &st,
            "POST",
            "/api/send",
            body_parent.as_bytes(),
            "fp-abc",
            &lim,
        );
        assert_eq!(code, 403, "敏感目录的上级目录也必须拒绝");
        let _ = std::fs::remove_dir_all(&outside);
    }

    /// 写接口只接受 application/json：跨源页面发 text/plain 属于「简单请求」能绕过预检，
    /// SameSite=Strict 挡不住「同站不同端口」的 NAS 场景。
    #[test]
    fn json_content_type_guard() {
        let mut h = HashMap::new();
        assert!(!json_content_type(&h), "没有 Content-Type 一律拒");
        h.insert("content-type".into(), "text/plain".into());
        assert!(!json_content_type(&h));
        h.insert(
            "content-type".into(),
            "application/json; charset=utf-8".into(),
        );
        assert!(json_content_type(&h));
    }

    #[test]
    fn send_accepts_paths_array_and_legacy_single_path() {
        // 纯解析层：数组、单值、空白项、两种写法都给一次
        let both: serde_json::Value = serde_json::json!({"paths":["a"," ","b"]});
        assert_eq!(send_paths_from(&both).len(), 2);
        let legacy: serde_json::Value = serde_json::json!({"path":" c "});
        assert_eq!(send_paths_from(&legacy).len(), 1);
        let empty: serde_json::Value = serde_json::json!({"paths":[],"path":""});
        assert!(send_paths_from(&empty).is_empty());

        // 接口层：一个路径都不给时应当明确拒绝，而不是开始一场空传输
        let (st, lim) = fixture("send-empty");
        let (code, _, body) = call(
            &st,
            "POST",
            "/api/send",
            br#"{"to":"127.0.0.1:53318","paths":[]}"#,
            "fp-abc",
            &lim,
        );
        assert_eq!(code, 400);
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("没有要发送的路径"), "实际返回：{text}");
    }

    #[test]
    fn management_endpoints_return_real_fields_and_hide_pair_code() {
        let (st, lim) = fixture("m1");
        let (code, _, body) = call(&st, "GET", "/", b"", "fp-abc", &lim);
        assert_eq!(code, 200);
        assert!(String::from_utf8_lossy(&body).contains("通传"));

        let (code, _, body) = call(&st, "GET", "/api/status", b"", "fp-abc", &lim);
        assert_eq!(code, 200);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(v["alias"], "验收设备");
        assert_eq!(v["fingerprint"], "fp-abc");

        // 接口冒烟不能只看「返回 200」，要确认敏感配置真的没漏出来
        let (_, _, body) = call(&st, "GET", "/api/settings", b"", "fp-abc", &lim);
        let text = String::from_utf8_lossy(&body);
        assert!(!text.contains("secret123"));
        assert!(!text.contains("pair_code"));

        let (code, _, _) = call(
            &st,
            "POST",
            "/api/settings",
            r#"{"alias":"新名字","autoAccept":false}"#.as_bytes(),
            "fp-abc",
            &lim,
        );
        assert_eq!(code, 200);
        let cfg = st.config.lock().unwrap();
        assert_eq!(cfg.alias, "新名字");
        assert!(!cfg.auto_accept);
    }

    /// 落盘失败时内存必须回滚：否则界面显示「已改」，重启又变回去，
    /// 而且 trust_mode 的 warn 审计会绕过去（没写进磁盘却记成已切）。
    #[test]
    fn settings_rolls_back_memory_when_save_fails() {
        let (st, lim) = fixture("rollback");
        let before = st.config.lock().unwrap().alias.clone();
        // 把配置文件的位置换成一个同名目录，save 必然失败（不用另造 state）
        let real_path = st.config_path.clone();
        std::fs::remove_file(&real_path).ok();
        std::fs::create_dir_all(&real_path).unwrap();
        let (code, _, _) = call(
            &st,
            "POST",
            "/api/settings",
            br#"{"alias":"should-not-stick"}"#,
            "fp",
            &lim,
        );
        assert_eq!(code, 500, "落盘失败必须回 500");
        assert_eq!(
            st.config.lock().unwrap().alias,
            before,
            "落盘失败后内存必须回滚到改前的值"
        );
        // 收尾：把目录删掉，避免影响其它用例
        std::fs::remove_dir_all(&real_path).ok();
    }

    /// 并发保存不许丢更新：最终磁盘内容必须包含最后一次请求的改动。
    #[test]
    fn settings_serialize_concurrent_saves() {
        let (st, lim) = fixture("concurrent");
        let st2 = st.clone();
        let h = std::thread::spawn(move || {
            let lim2 = RateLimit::new();
            call(
                &st2,
                "POST",
                "/api/settings",
                br#"{"alias":"first-writer"}"#,
                "fp",
                &lim2,
            )
        });
        let _ = call(
            &st,
            "POST",
            "/api/settings",
            br#"{"alias":"second-writer"}"#,
            "fp",
            &lim,
        );
        let _ = h.join().unwrap();
        // 磁盘上的内容必须与内存一致（不允许出现「内存乙、磁盘甲」）
        let mem = st.config.lock().unwrap().clone();
        let disk = crate::daemon::Config::load(&st.config_path)
            .expect("磁盘配置可读")
            .expect("磁盘上应有配置文件");
        assert_eq!(
            disk.alias, mem.alias,
            "磁盘与内存必须一致，不能有未落盘的修改"
        );
    }

    #[test]
    fn settings_writes_are_rate_limited() {
        let (st, lim) = fixture("m2");
        let mut last = 0;
        for _ in 0..11 {
            let (code, _, _) = call(
                &st,
                "POST",
                "/api/settings",
                br#"{"alias":"x"}"#,
                "fp",
                &lim,
            );
            last = code;
        }
        assert_eq!(last, 429);
    }

    #[test]
    fn trust_api_reflects_writes_immediately() {
        let (st, lim) = fixture("trust");
        let (code, _, body) = call(&st, "GET", "/api/trust", b"", "fp", &lim);
        assert_eq!(code, 200);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["mode"], "closed");
        assert_eq!(v["peers"].as_array().unwrap().len(), 0);

        // 接口批准后下一次 GET 就要看到；撤销后同理，不依赖重启
        let fp = "d4".repeat(32);
        let approve = format!(r#"{{"action":"approve","fp":"{fp}","alias":"接口设备"}}"#);
        let (code, _, _) = call(&st, "POST", "/api/trust", approve.as_bytes(), "fp", &lim);
        assert_eq!(code, 200);
        let (_, _, body) = call(&st, "GET", "/api/trust", b"", "fp", &lim);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["peers"].as_array().unwrap().len(), 1);
        assert_eq!(v["peers"][0]["alias"], "接口设备");

        let revoke = format!(r#"{{"action":"revoke","fp":"{fp}"}}"#);
        let (code, _, _) = call(&st, "POST", "/api/trust", revoke.as_bytes(), "fp", &lim);
        assert_eq!(code, 200);
        let (_, _, body) = call(&st, "GET", "/api/trust", b"", "fp", &lim);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["peers"].as_array().unwrap().len(), 0);

        // 非法指纹要明确 400，不能静默成功让用户以为批准了
        let (code, _, _) = call(
            &st,
            "POST",
            "/api/trust",
            br#"{"action":"approve","fp":"short"}"#,
            "fp",
            &lim,
        );
        assert_eq!(code, 400);
    }

    /// v0.21.0：管理页密码登录——设置/校验/会话有效。
    #[test]
    fn pwd_set_verify_and_session() {
        let dir = std::env::temp_dir().join(format!("tc-pwd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = WebAuth::new(&dir);
        assert!(!a.pwd_is_set());
        a.set_pwd("hunter2").unwrap();
        assert!(a.pwd_is_set());
        assert!(a.verify("hunter2"));
        assert!(!a.verify("wrong"));
        let sid = a.new_session();
        let mut h = HashMap::new();
        h.insert("cookie".into(), format!("x=1; manage_session={sid}"));
        assert!(a.session_valid(&h));
        let mut h2 = HashMap::new();
        h2.insert("cookie".into(), "manage_session=bogus".into());
        assert!(!a.session_valid(&h2));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v0.10：目录浏览与发送接口的守门条件。
    /// 没有指纹、路径不存在都必须明确拒绝——不能默默起一个永远连不上的发送任务。
    #[test]
    fn fs_and_send_endpoints_guard_inputs() {
        let (st, lim) = fixture("sendapi");
        let dir = std::env::temp_dir();
        let query = format!("path={}", dir.display());
        let (code, _, body) = route(&st, "GET", "/api/fs", &query, b"", "fp", &lim);
        assert_eq!(code, 200);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(v["dirs"].is_array(), "目录列表必须是数组：{v}");

        let (code, _, body) = call(
            &st,
            "POST",
            "/api/send",
            br#"{"to":"127.0.0.1:53318","path":"."}"#,
            "fp",
            &lim,
        );
        assert_eq!(code, 400);
        assert!(String::from_utf8_lossy(&body).contains("指纹"));

        let missing = dir.join("tc-web-not-exist-zzz");
        let payload = format!(
            r#"{{"to":"127.0.0.1:53318","fp":"{}","path":{}}}"#,
            "ab".repeat(32),
            serde_json::to_string(&missing.display().to_string()).unwrap()
        );
        let (code, _, _) = call(&st, "POST", "/api/send", payload.as_bytes(), "fp", &lim);
        assert_eq!(code, 400);
        assert!(
            st.send_job.lock().unwrap().is_none(),
            "被拒绝的请求不该留下任务"
        );
    }

    /// 管理页浏览页必须能看见文件：目录与文件分开返回，隐藏文件不列，前端有文件按钮。
    #[test]
    fn fs_lists_files_and_dirs_separately() {
        let dir = std::env::temp_dir().join(format!("tc-web-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("子目录")).unwrap();
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        std::fs::write(dir.join(".hidden.txt"), b"h").unwrap();

        let (st, lim) = fixture("files");
        let query = format!("path={}", dir.display());
        let (code, _, body) = route(&st, "GET", "/api/fs", &query, b"", "fp", &lim);
        assert_eq!(code, 200);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(v["dirs"].is_array(), "目录列表必须是数组：{v}");
        assert!(v["dirs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d.as_str().unwrap().ends_with("子目录")));
        assert!(v["files"].is_array(), "文件列表必须是数组：{v}");
        let files = v["files"].as_array().unwrap();
        assert!(
            files.iter().any(|f| f.as_str().unwrap().ends_with("a.txt")),
            "文件应可见：{v}"
        );
        assert!(
            !files
                .iter()
                .any(|f| f.as_str().unwrap().ends_with(".hidden.txt")),
            "隐藏文件不该列出：{v}"
        );
        assert!(PAGE.contains("data-file"), "页面要渲染文件按钮");
    }

    /// v0.20：配对二维码的生成、查看与作废。
    /// 关键点：POST 会换新码（旧码立刻失效），GET 不能换码，作废后不再返回二维码。
    #[test]
    fn pair_qr_endpoint_issues_rotates_and_revokes() {
        let (st, lim) = fixture("pair");
        let (code, _, body) = call(
            &st,
            "POST",
            "/api/pair",
            br#"{"addr":"192.168.1.9:53318"}"#,
            "fp-pair",
            &lim,
        );
        assert_eq!(code, 200);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["active"], true);
        assert_eq!(v["addr"], "192.168.1.9:53318");
        assert!(v["svg"].as_str().unwrap().contains("<svg"));
        let first_exp = v["expires"].as_i64().unwrap();
        let first_code = st.pair.active().unwrap().token;

        // GET 只是查看，必须沿用同一次性令牌
        let (_, _, body) = call(&st, "GET", "/api/pair", b"", "fp-pair", &lim);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["active"], true);
        assert_eq!(v["expires"].as_i64().unwrap(), first_exp);
        assert_eq!(st.pair.active().unwrap().token, first_code);

        // 再次 POST 是「重新生成」：旧码必须作废
        let (_, _, _) = call(
            &st,
            "POST",
            "/api/pair",
            br#"{"addr":"192.168.1.9:53318"}"#,
            "fp-pair",
            &lim,
        );
        let second = st.pair.active().unwrap().token;
        assert_ne!(first_code, second);

        let (_, _, body) = call(&st, "POST", "/api/pair/revoke", b"{}", "fp-pair", &lim);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], true);
        assert!(st.pair.active().is_none());
        let (_, _, body) = call(&st, "GET", "/api/pair", b"", "fp-pair", &lim);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["active"], false);
    }

    /// 配对的页面区块与脚本必须真的在页面上，不能只写了后端接口。
    #[test]
    fn page_contains_pair_section() {
        assert!(PAGE.contains("配对（扫码）"));
        assert!(PAGE.contains("/api/pair"));
        assert!(PAGE.contains("立即作废"));
    }

    #[test]
    fn page_follows_design_floor() {
        // 纯 Rust 自检代替 Node 版 sloplint：项目禁止引入 Node 检查脚本
        assert!(PAGE.contains(":root{"));
        assert!(PAGE.contains(":focus-visible"));
        assert!(PAGE.contains("prefers-reduced-motion"));
        assert!(PAGE.contains("overflow-x:clip"));
        assert!(PAGE.contains("信任设备"));
        assert!(!PAGE.contains("transition: all"));
        assert!(!PAGE.contains("100vw"));
        assert!(!PAGE.contains("<script src"));
        assert!(!PAGE.contains("https://"));
    }

    /// 首启设置密码只能从本机发起：同网段任何人都能抢先设密码，等于拿到写盘/批准指纹的权限。
    #[test]
    fn setup_only_accepts_loopback_peer() {
        // 判定函数只认 127.0.0.1 / ::1，不把整个 127.0.0.0/8 或网卡地址算本机
        assert!(peer_is_local(SocketAddr::from(([127, 0, 0, 1], 53319))));
        assert!(peer_is_local(SocketAddr::from((
            Ipv6Addr::LOCALHOST,
            53319
        ))));
        assert!(!peer_is_local(SocketAddr::from((
            [192, 168, 95, 18],
            53319
        ))));
        assert!(!peer_is_local(SocketAddr::from(([127, 0, 0, 2], 53319))));
        assert!(!peer_is_local(SocketAddr::from(([8, 8, 8, 8], 53319))));

        let dir = std::env::temp_dir().join(format!("tc-setup-peer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let auth = WebAuth::new(&dir);
        let (st, _) = fixture("setup-peer");
        let body = br#"{"password":"pass123456"}"#;

        // 非本地对端：即使尚未设置密码也必须拒绝，且密码不能被设上
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let (server, _) = listener.accept().unwrap();
        handle_setup(
            server,
            &st,
            &auth,
            body,
            Some(SocketAddr::from(([192, 168, 95, 18], 44444))),
            &HashMap::new(),
        )
        .unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        assert!(reply.starts_with("HTTP/1.1 403 "), "{reply}");
        assert!(reply.contains("仅允许本机"), "{reply}");
        assert!(!auth.pwd_is_set(), "非本地请求不能设上密码");

        // 本机对端：正常设置密码
        let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let port2 = listener2.local_addr().unwrap().port();
        let mut client2 = TcpStream::connect(("127.0.0.1", port2)).unwrap();
        let (server2, _) = listener2.accept().unwrap();
        let peer = server2.peer_addr().unwrap();
        handle_setup(server2, &st, &auth, body, Some(peer), &HashMap::new()).unwrap();
        let mut reply2 = String::new();
        client2.read_to_string(&mut reply2).unwrap();
        assert!(reply2.starts_with("HTTP/1.1 200 "), "{reply2}");
        assert!(auth.pwd_is_set(), "本机请求应能设置密码");
    }

    /// 反向代理场景：peer 是 127.0.0.1 但请求带 X-Forwarded-For，必须拒绝 setup，
    /// 否则外网访客借本机反代就能抢先设置管理密码。
    #[test]
    fn setup_rejects_proxied_loopback_request() {
        let dir = std::env::temp_dir().join(format!("tc-web-setup-proxy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let auth = WebAuth::new(&dir);
        let (st, _) = fixture("setup-proxy");
        let body = br#"{"pwd":"12345678"}"#;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let (server, _) = listener.accept().unwrap();
        let peer = server.peer_addr().unwrap();
        let mut headers = HashMap::new();
        headers.insert("x-forwarded-for".into(), "203.0.113.7".into());
        handle_setup(server, &st, &auth, body, Some(peer), &headers).unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        assert!(reply.starts_with("HTTP/1.1 403 "), "{reply}");
        assert!(reply.contains("代理"), "{reply}");
        assert!(!auth.pwd_is_set(), "代理请求不能设上密码");
        let _ = fs::remove_dir_all(&dir);
    }

    /// 安全区文案必须和 Config::default() 的 closed 一致，不能说成「默认关闭」。
    #[test]
    fn security_copy_matches_closed_default() {
        assert_eq!(Config::default().trust_mode, "closed");
        assert!(
            PAGE.contains("默认开启严格配对（closed，需配对/批准）"),
            "安全区应说明默认 closed"
        );
        assert!(
            !PAGE.contains("默认关闭：同网段能搜到就能传"),
            "旧文案与默认 closed 相反"
        );
        assert!(!PAGE.contains("默认关闭）"), "严格配对模式不能写成默认关闭");
    }
}
