//! v0.2 加密层：自签证书 + TLS 1.3 + 指纹固定。
//! 不走公共 CA 链，也不做域名校验——局域网里设备 IP 会变，证书是自签的，
//! 唯一稳定的身份是「证书本身的哈希」。这与 LocalSend 的做法一致，但我们是自己实现。

use rcgen::{generate_simple_self_signed, CertifiedKey};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{ring::default_provider, CryptoProvider};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    crypto, ClientConfig, DigitallySignedStruct, DistinguishedName, Error as TlsError,
    ServerConfig, SignatureScheme,
};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const CERT_FILE: &str = "identity.cer";
const KEY_FILE: &str = "identity.key";

/// 一台设备的长期身份。证书和私钥存成 DER 二进制而不是 PEM，省掉一层解析依赖。
#[derive(Clone)]
pub struct Identity {
    pub cert_der: Vec<u8>,
    pub key_der: Vec<u8>,
    pub fingerprint: [u8; 32],
}

/// 原子写：先写同目录临时文件再 rename，避免崩溃留下半截文件却仍“存在”。
///
/// 临时名带 pid + 单调计数：同一进程两个线程若共用 `.{name}.tmp-<pid>`，会互相覆盖写入，
/// 交错 rename 后可能得到「cert 来自 A、key 来自 B」。权限在创建时就设好（私钥 0600），
/// 而不是落盘后再 chmod —— 那中间有个 0644 的窗口。
fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("identity");
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".{name}.tmp-{}-{seq}", std::process::id()));
    {
        let mut o = fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(mode);
        }
        #[cfg(not(unix))]
        let _ = mode;
        // 上次 SIGKILL 可能留下同名 tmp（PID 复用时会撞名）：删掉重建，别直接失败。
        let mut f = match o.open(&tmp) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let _ = fs::remove_file(&tmp);
                o.open(&tmp)?
            }
            Err(e) => return Err(e),
        };
        f.write_all(bytes)?;
        // rename 只换名字；掉电时临时文件内容可能还没落盘，会留下 0 字节 key/cer。
        f.sync_all()?;
    }
    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// 身份创建锁：同一进程用静态 Mutex，跨进程用 create_new 的锁文件。
/// 首次创建时两个线程/进程同时看到「两个文件都不存在」，会各自生成一套证书对，
/// 交错 rename 后变成 cert 来自 A、key 来自 B —— TLS 握手永久失败，设备表现为「谁都连不上」。
struct IdentityLock(PathBuf);

impl Drop for IdentityLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn acquire_identity_lock(dir: &Path) -> io::Result<IdentityLock> {
    use std::time::Duration;
    let path = dir.join(".identity.lock");
    for _ in 0..50 {
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut f) => {
                use std::io::Write;
                let _ = writeln!(f, "{}", std::process::id());
                return Ok(IdentityLock(path));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                // 陈旧锁（上次进程被杀）：超过 30 秒就清掉重试
                let stale = fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .map(|t| t.elapsed().map(|d| d.as_secs() > 30).unwrap_or(false))
                    .unwrap_or(false);
                if stale {
                    // 不能直接 remove：两个进程同时判定 stale 会互相删掉对方刚创建的锁，
                    // 双双进入创建区。rename 到唯一名字只有一个能成功，另一个继续等。
                    let nanos = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_nanos())
                        .unwrap_or(0);
                    let aside = dir.join(format!(
                        ".identity.lock.stale-{}-{nanos}",
                        std::process::id()
                    ));
                    if fs::rename(&path, &aside).is_ok() {
                        let _ = fs::remove_file(&aside);
                    }
                    continue;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other(
        "等待身份文件锁超时（另一个进程正在创建身份）",
    ))
}

/// 收紧身份文件的权限：私钥 0600、证书 0644、身份目录 0700（仅 unix；Windows 无此语义，跳过）。
fn harden_identity_files(dir: &Path, cert_path: &Path, key_path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // 目录 0700：防止别人读取/替换其中的身份文件
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        // 私钥 0600：最关键的一项，必须可写可读但不对组/其他开放
        fs::set_permissions(key_path, fs::Permissions::from_mode(0o600))?;
        // 证书本身公开，0644 即可
        let _ = fs::set_permissions(cert_path, fs::Permissions::from_mode(0o644));
    }
    #[cfg(not(unix))]
    {
        let _ = (dir, cert_path, key_path);
    }
    Ok(())
}

impl Identity {
    pub fn load_or_create(dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let cert_path = dir.join(CERT_FILE);
        let key_path = dir.join(KEY_FILE);
        // 快路径：两个文件都已存在 = 创建方已完成两次原子 rename，直接读，不抢锁。
        // 这样身份目录只读（如容器只读挂载）时也能用，而不是因为写不了锁文件而失败。
        if cert_path.exists() && key_path.exists() {
            return Self::finish(dir, &cert_path, &key_path);
        }
        // 进程内串行 + 跨进程锁文件；拿到锁后重新判断文件是否存在（别的进程可能刚建好）
        static IDENTITY_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _process_guard = IDENTITY_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _file_lock = acquire_identity_lock(dir)?;
        if cert_path.exists() && key_path.exists() {
            return Self::finish(dir, &cert_path, &key_path);
        }
        match (cert_path.exists(), key_path.exists()) {
            // 理论上到不了（锁内已判过），保守起见还是走读文件
            (true, true) => {}
            (false, false) => {
                let CertifiedKey { cert, key_pair } =
                    generate_simple_self_signed(vec!["localhost".into()])
                        .map_err(|e| io::Error::other(e.to_string()))?;
                let c = cert.der().to_vec();
                let k = key_pair.serialize_der();
                // 原子落盘：先写临时文件再 rename，避免崩溃时留下半截 key/cer 却仍“存在”。
                // 私钥创建时就 0600：默认 umask 022 会落成 0644，NAS 上其它本地用户可读，
                // 拿到私钥+公开证书即可冒充本机 TLS 身份（对已信任设备做中间人）。
                write_atomic(&cert_path, &c, 0o644)?;
                write_atomic(&key_path, &k, 0o600)?;
            }
            // 只有一个存在 = 身份半损坏。绝不能静默重新生成：那会换掉指纹，
            // 所有按旧指纹 pin/信任的对端全部认不出本机（表现为「突然谁都不认识本机」）。
            // 明确报错，让用户从备份恢复或显式删除两个文件后重建。
            (true, false) => {
                return Err(io::Error::other(format!(
                    "身份不完整：{} 存在但 {} 缺失；为避免指纹变化，拒绝自动重建。请从备份恢复，或同时删除两个文件后重新生成",
                    cert_path.display(),
                    key_path.display()
                )))
            }
            (false, true) => {
                return Err(io::Error::other(format!(
                    "身份不完整：{} 存在但 {} 缺失；为避免指纹变化，拒绝自动重建。请从备份恢复，或同时删除两个文件后重新生成",
                    key_path.display(),
                    cert_path.display()
                )))
            }
        };
        Self::finish(dir, &cert_path, &key_path)
    }

    /// 读入（或刚写好的）两个文件，收紧权限并校验配对关系。
    fn finish(dir: &Path, cert_path: &Path, key_path: &Path) -> io::Result<Self> {
        let cert_der = fs::read(cert_path)?;
        let key_der = fs::read(key_path)?;
        // 每次加载都收紧一次权限：老版本升级可能留下 0644 的私钥，
        // 或上次在 chmod 之前被杀。失败不阻断（Windows 无此语义）。
        let _ = harden_identity_files(dir, cert_path, key_path);
        let id = Self {
            fingerprint: *blake3::hash(&cert_der).as_bytes(),
            cert_der,
            key_der,
        };
        // 校验 cert 与 key 是不是一对：rustls 在 with_single_cert 时会对不上直接报错。
        // 并发创建被打断、文件被手工替换都会在这里暴露，而不是等到每次握手才失败。
        server_config(&id).map_err(|e| {
            io::Error::other(format!(
                "身份文件不匹配（cert 与 key 不是一对，可能上次创建被并发打断）：{e}；\
                 请从备份恢复，或同时删除 {} 与 {} 后重新生成（会换指纹）",
                cert_path.display(),
                key_path.display()
            ))
        })?;
        Ok(id)
    }

    pub fn fingerprint_hex(&self) -> String {
        hex(&self.fingerprint)
    }

    pub fn parse_fingerprint(text: &str) -> io::Result<[u8; 32]> {
        let s = text.trim().to_ascii_lowercase();
        // 先按字节校验：只判 len()==64 不够——64 字节的非 ASCII 串（如 21 个汉字 + 1 个字母）
        // 后面按 &s[i*2..i*2+2] 切片会落在字符中间，直接 panic。指纹是网络输入，必须挡住。
        if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "fingerprint must be 64 hex characters",
            ));
        }
        let mut out = [0u8; 32];
        for (i, chunk) in s.as_bytes().chunks(2).enumerate() {
            // 上面已保证全是 ASCII 十六进制字符，这里按字节算，不再依赖字符边界
            let hi = (chunk[0] as char).to_digit(16).unwrap_or(0) as u8;
            let lo = (chunk[1] as char).to_digit(16).unwrap_or(0) as u8;
            out[i] = (hi << 4) | lo;
        }
        Ok(out)
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

pub fn server_config(id: &Identity) -> io::Result<Arc<ServerConfig>> {
    let provider = Arc::new(default_provider());
    let cert = CertificateDer::from(id.cert_der.clone());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(id.key_der.clone()));
    let config = ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| io::Error::other(e.to_string()))?
        // 索取客户端证书，但不在握手层拒绝：信任与否由会话层判定，
        // 这样能回一句「untrusted <指纹>」，而不是让对端只看到 TLS alert。
        .with_client_cert_verifier(Arc::new(OfferAnyClientCert { provider }))
        .with_single_cert(vec![cert], key)
        .map_err(|e| io::Error::other(e.to_string()))?;
    Ok(Arc::new(config))
}

pub fn client_config(expected: [u8; 32]) -> io::Result<Arc<ClientConfig>> {
    build_client_config(expected, None)
}

/// 发送端带自己的长期证书：接收端的信任门禁要靠它拿到「发送方是谁」的证据。
pub fn client_config_with_identity(
    expected: [u8; 32],
    id: &Identity,
) -> io::Result<Arc<ClientConfig>> {
    build_client_config(expected, Some(id))
}

fn build_client_config(expected: [u8; 32], id: Option<&Identity>) -> io::Result<Arc<ClientConfig>> {
    let provider = Arc::new(default_provider());
    let verifier = PinVerifier {
        expected,
        provider: provider.clone(),
    };
    let builder = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| io::Error::other(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier));
    let config = match id {
        Some(id) => builder
            .with_client_auth_cert(
                vec![CertificateDer::from(id.cert_der.clone())],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(id.key_der.clone())),
            )
            .map_err(|e| io::Error::other(e.to_string()))?,
        // 旧路径保留：只用于明确选择不带证书的排障场景
        None => builder.with_no_client_auth(),
    };
    Ok(Arc::new(config))
}

/// 客户端证书一律收下，只把「是谁」交给上层。
/// `client_auth_mandatory = false`：旧客户端不带证书也能完成握手，
/// 随后由版本检查给出可读提示，而不是在这里丢一句 TLS error。
#[derive(Debug)]
struct OfferAnyClientCert {
    provider: Arc<CryptoProvider>,
}

impl ClientCertVerifier for OfferAnyClientCert {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        false
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        // 我们不按 CA 链信任任何证书，给空提示让客户端「有证书就出示」
        &[]
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, TlsError> {
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// 只认「证书 DER 的 BLAKE3 等于期望指纹」，不看 CA、不看 SAN、不看有效期。
/// 局域网里 IP 会变、证书是自签的，强行做域名校验只会让每次换网络都连不上。
/// 签名验证仍然委托给 ring，所以中间人即便伪造同样长度的哈希也过不了握手。
#[derive(Debug)]
struct PinVerifier {
    expected: [u8; 32],
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        if !intermediates.is_empty()
            || *blake3::hash(end_entity.as_ref()).as_bytes() != self.expected
        {
            return Err(TlsError::General("certificate fingerprint mismatch".into()));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 64 字节但非 ASCII（21 个汉字 + 1 个字母）的指纹必须报「格式不对」，
    /// 不能 panic：以前只判 len()==64 就按字节切片，会落在字符中间直接崩线程。
    #[test]
    fn fingerprint_rejects_non_ascii_64_bytes() {
        let bad = "中".repeat(21) + "a";
        assert_eq!(bad.len(), 64, "构造 64 字节的非 ASCII 串");
        assert!(Identity::parse_fingerprint(&bad).is_err());
    }

    #[test]
    fn fingerprint_roundtrip() {
        let id = Identity {
            cert_der: vec![1, 2, 3],
            key_der: vec![],
            fingerprint: [7u8; 32],
        };
        let text = id.fingerprint_hex();
        assert_eq!(Identity::parse_fingerprint(&text).unwrap(), [7u8; 32]);
        assert!(Identity::parse_fingerprint("abc").is_err());
    }
}
