//! 最小 HTTPS/HTTP GET 客户端，只服务「检查更新 / 下载安装包」。
//!
//! 为什么不引 reqwest/ureq：核心库一直刻意压低依赖（rustls + ring 已经在树里，
//! 公共 CA 根证书只差一份静态表）。更新场景只需要 GET + 重定向 + chunked，
//! 自写这一百多行比再背一整套 HTTP 栈更好审。
//!
//! 边界（写清楚，避免被当成通用客户端用）：
//! - 只支持 GET；
//! - 只支持 `Content-Length` / `chunked`，不支持 gzip（请求里明确 `Accept-Encoding: identity`）；
//! - 不读系统代理，不做连接复用；
//! - https → http 的重定向直接拒绝，避免被降级劫持。
//!
//! `http://` 只在显式测试地址（本地假服务）里使用；正式更新地址一律 https。

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

const MAX_REDIRECTS: usize = 5;
const MAX_HEAD_BYTES: usize = 64 * 1024;
/// 检查更新时响应体上限：GitHub 的 release JSON 远小于此，超过按异常处理。
pub const MAX_BODY_BYTES: u64 = 8 * 1024 * 1024;

fn ua() -> &'static str {
    // 运行时拼一次即可；GitHub 对缺少 UA 的请求会返回 403
    static UA: OnceLock<String> = OnceLock::new();
    UA.get_or_init(|| format!("tongchuan/{}", env!("CARGO_PKG_VERSION")))
}

/// 一个已读完整的响应（只给检查更新这种小响应体用）。
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Debug, Clone)]
struct Url {
    secure: bool,
    host: String,
    port: u16,
    /// 以 `/` 开头，含 query
    path: String,
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.to_string())
}

fn parse_url(raw: &str) -> io::Result<Url> {
    let raw = raw.trim();
    let (scheme, rest) = raw
        .split_once("://")
        .ok_or_else(|| bad("URL 缺少 scheme（需要 https://）"))?;
    let secure = match scheme.to_ascii_lowercase().as_str() {
        "https" => true,
        "http" => false,
        other => return Err(bad(&format!("不支持的 scheme: {other}"))),
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    // 去掉 userinfo（GitHub 不会用，但别让它混进 Host）
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => (
            h.to_string(),
            p.parse::<u16>().map_err(|_| bad("URL 端口超出范围"))?,
        ),
        _ => (authority.to_string(), if secure { 443 } else { 80 }),
    };
    if host.is_empty() {
        return Err(bad("URL 缺少主机名"));
    }
    let path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    Ok(Url {
        secure,
        host,
        port,
        path,
    })
}

/// 解析重定向目标：绝对 URL、协议相对（//host/path）、绝对路径、相对路径。
fn resolve_redirect(base: &Url, location: &str) -> io::Result<Url> {
    let loc = location.trim();
    if loc.is_empty() {
        return Err(bad("重定向缺少 Location"));
    }
    if let Some((scheme, _)) = loc.split_once("://") {
        let target = parse_url(loc)?;
        let scheme = scheme.to_ascii_lowercase();
        if scheme == "http" && base.secure {
            return Err(bad("拒绝 https → http 的降级重定向"));
        }
        return Ok(target);
    }
    if let Some(rest) = loc.strip_prefix("//") {
        let scheme = if base.secure { "https" } else { "http" };
        return parse_url(&format!("{scheme}://{rest}"));
    }
    if loc.starts_with('/') {
        return Ok(Url {
            path: loc.to_string(),
            ..base.clone()
        });
    }
    // 相对路径：拼到当前路径的目录上，再交回 parse 收敛 `..`
    let dir = match base.path.rfind('/') {
        Some(i) => &base.path[..=i],
        None => "/",
    };
    let mut joined = format!("{dir}{loc}");
    // 处理 `..`：够更新场景用，不做完整 RFC 3986 归一化
    while let Some(i) = joined.find("/../") {
        let prefix = &joined[..i];
        let cut = prefix.rfind('/').unwrap_or(0);
        joined = format!("{}/{}", &joined[..cut], &joined[i + 4..]);
    }
    Ok(Url {
        path: joined,
        ..base.clone()
    })
}

fn tls_config() -> io::Result<Arc<ClientConfig>> {
    static CONFIG: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let mut roots = RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let cfg = ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|e| e.to_string())?
                .with_root_certificates(roots)
                .with_no_client_auth();
            Ok(Arc::new(cfg))
        })
        .clone()
        .map_err(io::Error::other)
}

trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

struct Conn {
    inner: Box<dyn ReadWrite>,
    buf: Vec<u8>,
    pos: usize,
    deadline: Instant,
}

impl Conn {
    fn remaining(&self) -> io::Result<Duration> {
        let now = Instant::now();
        if now >= self.deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "更新请求超时（网络不通或太慢）",
            ));
        }
        Ok(self.deadline - now)
    }

    fn fill(&mut self) -> io::Result<usize> {
        self.remaining()?;
        let mut tmp = [0u8; 16 * 1024];
        let n = self.inner.read(&mut tmp)?;
        if n > 0 {
            self.buf.extend_from_slice(&tmp[..n]);
        }
        Ok(n)
    }

    fn read_line(&mut self, max: usize) -> io::Result<String> {
        let mut out = Vec::new();
        loop {
            if self.pos >= self.buf.len() {
                let n = self.fill()?;
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "响应头未读完连接就关了",
                    ));
                }
                continue;
            }
            let b = self.buf[self.pos];
            self.pos += 1;
            if b == b'\n' {
                if out.last() == Some(&b'\r') {
                    out.pop();
                }
                return String::from_utf8(out)
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "响应头不是 UTF-8"));
            }
            out.push(b);
            if out.len() > max {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "响应头过长"));
            }
        }
    }

    /// 从缓冲或连接里凑满 n 字节，逐块交给 sink。
    fn copy_exact(
        &mut self,
        mut n: u64,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<u64> {
        let mut done = 0u64;
        while n > 0 {
            if self.pos >= self.buf.len() {
                let got = self.fill()?;
                if got == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "下载中途连接断开",
                    ));
                }
                if self.buf.len() > 1 << 20 {
                    // 及时丢弃已消费的前缀，避免大文件下载时缓冲无限增长
                    self.buf.drain(..self.pos);
                    self.pos = 0;
                }
            }
            let avail = (self.buf.len() - self.pos) as u64;
            let take = avail.min(n) as usize;
            sink(&self.buf[self.pos..self.pos + take])?;
            self.pos += take;
            n -= take as u64;
            done += take as u64;
        }
        Ok(done)
    }

    fn copy_to_end(&mut self, sink: &mut dyn FnMut(&[u8]) -> io::Result<()>) -> io::Result<u64> {
        let mut done = 0u64;
        loop {
            if self.pos < self.buf.len() {
                let tail: Vec<u8> = self.buf[self.pos..].to_vec();
                sink(&tail)?;
                done += tail.len() as u64;
                self.pos = self.buf.len();
                self.buf.clear();
                self.pos = 0;
            }
            let got = self.fill()?;
            if got == 0 {
                return Ok(done);
            }
        }
    }
}

struct Head {
    status: u16,
    headers: Vec<(String, String)>,
}

fn read_head(conn: &mut Conn) -> io::Result<Head> {
    let status_line = conn.read_line(MAX_HEAD_BYTES)?;
    let mut parts = status_line.splitn(3, ' ');
    let proto = parts.next().unwrap_or("");
    if !proto.starts_with("HTTP/") {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "响应不是 HTTP"));
    }
    let status = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "响应状态行不合法"))?;
    let mut headers = Vec::new();
    loop {
        let line = conn.read_line(MAX_HEAD_BYTES)?;
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
        if headers.len() > 200 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "响应头过多"));
        }
    }
    Ok(Head { status, headers })
}

fn header_of<'a>(head: &'a Head, name: &str) -> Option<&'a str> {
    head.headers
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

/// 把响应体流式交给 sink，返回写入字节数。
fn stream_body(
    conn: &mut Conn,
    head: &Head,
    sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<u64> {
    let chunked = header_of(head, "transfer-encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false);
    if chunked {
        let mut total = 0u64;
        loop {
            let line = conn.read_line(MAX_HEAD_BYTES)?;
            let size_text = line.split(';').next().unwrap_or("").trim();
            let size = u64::from_str_radix(size_text, 16)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "chunked 长度不合法"))?;
            if size == 0 {
                // 读掉 trailer 直到空行
                loop {
                    let l = conn.read_line(MAX_HEAD_BYTES)?;
                    if l.is_empty() {
                        break;
                    }
                }
                return Ok(total);
            }
            total += conn.copy_exact(size, sink)?;
            let _ = conn.read_line(4)?; // chunk 后的 CRLF
        }
    }
    if let Some(len) = header_of(head, "content-length") {
        let len = len
            .trim()
            .parse::<u64>()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Content-Length 不合法"))?;
        return conn.copy_exact(len, sink);
    }
    conn.copy_to_end(sink)
}

fn connect(url: &Url, deadline: Instant) -> io::Result<Conn> {
    // 域名可能同时解析出 IPv4/IPv6。只取第一条时，若本机 IPv6 没路由就会直接失败，
    // 而换 IPv4 本来能通（国内网络常见）——所以逐个尝试，全部失败才报最后一个错。
    let addrs: Vec<std::net::SocketAddr> =
        (url.host.as_str(), url.port).to_socket_addrs()?.collect();
    if addrs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "域名解析失败",
        ));
    }
    let mut last_err: Option<io::Error> = None;
    let mut connected: Option<TcpStream> = None;
    for addr in addrs {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match TcpStream::connect_timeout(&addr, remaining.min(Duration::from_secs(5))) {
            Ok(s) => {
                connected = Some(s);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let tcp = connected.ok_or_else(|| {
        last_err.unwrap_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "连接超时"))
    })?;
    // 单次 read 的空闲超时；总时长由 deadline 再兜一层
    tcp.set_read_timeout(Some(Duration::from_secs(15)))?;
    tcp.set_write_timeout(Some(Duration::from_secs(10)))?;
    let inner: Box<dyn ReadWrite> = if url.secure {
        let cfg = tls_config()?;
        let name = ServerName::try_from(url.host.clone())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        let conn = ClientConnection::new(cfg, name)
            .map_err(|e| io::Error::other(format!("TLS 初始化失败: {e}")))?;
        Box::new(StreamOwned::new(conn, tcp))
    } else {
        Box::new(tcp)
    };
    Ok(Conn {
        inner,
        buf: Vec::new(),
        pos: 0,
        deadline,
    })
}

fn send_request(conn: &mut Conn, url: &Url) -> io::Result<()> {
    let host_header = if (url.secure && url.port == 443) || (!url.secure && url.port == 80) {
        url.host.clone()
    } else {
        format!("{}:{}", url.host, url.port)
    };
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {host_header}\r\nUser-Agent: {}\r\nAccept: application/vnd.github+json\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n",
        url.path,
        ua()
    );
    conn.inner.write_all(req.as_bytes())?;
    conn.inner.flush()
}

fn request(url: &Url, deadline: Instant) -> io::Result<(Head, Conn)> {
    let mut conn = connect(url, deadline)?;
    send_request(&mut conn, url)?;
    let head = read_head(&mut conn)?;
    Ok((head, conn))
}

fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

/// 发起 GET 并读完整响应体（上限 [`MAX_BODY_BYTES`]）。
pub fn get(raw_url: &str, timeout: Duration) -> io::Result<Response> {
    let deadline = Instant::now() + timeout;
    let mut url = parse_url(raw_url)?;
    let mut redirects = 0usize;
    loop {
        let (head, mut conn) = match request(&url, deadline) {
            Ok(v) => v,
            Err(e) if is_tls_hostname_error(&e) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("TLS 证书校验失败（{}）：{e}", url.host),
                ));
            }
            Err(e) => return Err(e),
        };
        if is_redirect(head.status) {
            let location = header_of(&head, "location")
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "重定向缺少 Location"))?;
            let next = resolve_redirect(&url, location)?;
            redirects += 1;
            if redirects > MAX_REDIRECTS {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "重定向次数过多"));
            }
            url = next;
            continue;
        }
        let mut body = Vec::new();
        let mut total = 0u64;
        stream_body(&mut conn, &head, &mut |chunk| {
            total += chunk.len() as u64;
            if total > MAX_BODY_BYTES {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "响应体超过上限"));
            }
            body.extend_from_slice(chunk);
            Ok(())
        })?;
        return Ok(Response {
            status: head.status,
            headers: head.headers,
            body,
        });
    }
}

/// 流式下载：不把整个文件读进内存，边下边交给 sink。
/// 返回 `(状态码, 已下载字节数)`；非 2xx 时 sink 不会被调用。
pub fn download<F>(raw_url: &str, timeout: Duration, mut on_chunk: F) -> io::Result<(u16, u64)>
where
    F: FnMut(&[u8]) -> io::Result<()>,
{
    let deadline = Instant::now() + timeout;
    let mut url = parse_url(raw_url)?;
    let mut redirects = 0usize;
    loop {
        let (head, mut conn) = request(&url, deadline)?;
        if is_redirect(head.status) {
            let location = header_of(&head, "location")
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "重定向缺少 Location"))?;
            url = resolve_redirect(&url, location)?;
            redirects += 1;
            if redirects > MAX_REDIRECTS {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "重定向次数过多"));
            }
            continue;
        }
        if !(200..300).contains(&head.status) {
            return Ok((head.status, 0));
        }
        let n = stream_body(&mut conn, &head, &mut on_chunk)?;
        return Ok((head.status, n));
    }
}

fn is_tls_hostname_error(e: &io::Error) -> bool {
    let s = e.to_string().to_ascii_lowercase();
    s.contains("certificate") || s.contains("invalidcertificate") || s.contains("notvalidforname")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::thread;

    fn serve_once(response: &'static [u8]) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                // 读完请求头再回，避免客户端还在写就被我们关掉
                let mut reader = BufReader::new(s.try_clone().unwrap());
                let mut line = String::new();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    if line == "\r\n" || line == "\n" {
                        break;
                    }
                }
                let _ = s.write_all(response);
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn parses_url_and_defaults_ports() {
        let u = parse_url("https://api.github.com/repos/x/y/releases/latest?per_page=1").unwrap();
        assert!(u.secure);
        assert_eq!(u.host, "api.github.com");
        assert_eq!(u.port, 443);
        assert_eq!(u.path, "/repos/x/y/releases/latest?per_page=1");

        let u = parse_url("http://example.com:8080/a").unwrap();
        assert!(!u.secure);
        assert_eq!(u.port, 8080);
    }

    #[test]
    fn resolves_redirects() {
        let base = parse_url("https://github.com/a/b/c").unwrap();
        assert_eq!(
            resolve_redirect(&base, "https://objects.example.com/x")
                .unwrap()
                .host,
            "objects.example.com"
        );
        assert_eq!(
            resolve_redirect(&base, "/d").unwrap().path,
            "/d",
            "绝对路径应只换 path"
        );
        let rel = resolve_redirect(&base, "d/../e").unwrap();
        assert_eq!(rel.path, "/a/b/e");
        let proto = resolve_redirect(&base, "//cdn.example.com/z").unwrap();
        assert!(proto.secure);
        assert_eq!(proto.host, "cdn.example.com");
        assert!(
            resolve_redirect(&base, "http://evil.example.com/x").is_err(),
            "https 不得降级到 http"
        );
    }

    #[test]
    fn reads_chunked_body() {
        let resp: &'static [u8] = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        let base = serve_once(resp);
        let r = get(&base, Duration::from_secs(5)).unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.body, b"hello world");
    }

    #[test]
    fn follows_redirect_and_reads_length_body() {
        // 第一跳 302 到第二跳；第二跳用 Content-Length 返回
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let target = format!("http://{addr}/final");
        thread::spawn(move || {
            for (i, _) in [(0, ()), (1, ())] {
                let (mut s, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(s.try_clone().unwrap());
                let mut line = String::new();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    if line == "\r\n" || line == "\n" {
                        break;
                    }
                }
                if i == 0 {
                    let _ = s.write_all(
                        format!(
                            "HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\n\r\n"
                        )
                        .as_bytes(),
                    );
                } else {
                    let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc");
                }
            }
        });
        let r = get(&format!("http://{addr}/start"), Duration::from_secs(5)).unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.body, b"abc");
    }

    #[test]
    fn download_streams_bytes() {
        let resp: &'static [u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\n\x00\x01\x02\x03";
        let base = serve_once(resp);
        let mut got = Vec::new();
        let (status, n) = download(&format!("{base}/f"), Duration::from_secs(5), |c| {
            got.extend_from_slice(c);
            Ok(())
        })
        .unwrap();
        assert_eq!(status, 200);
        assert_eq!(n, 4);
        assert_eq!(got, vec![0, 1, 2, 3]);
    }
}
