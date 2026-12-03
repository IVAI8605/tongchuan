use std::io;

/// 错误分类：AI 靠退出码区分「命令写错」「被对端拒绝」「配置错」「运行失败」。
///
/// 现状：`PeerRejected`(3) 已由 `from_peer_or_io` 在 send / resend / flush / update / dests
/// 等命令上接线，对端 untrusted / BUSY / 版本不兼容会退 3；`Config`(4) 仍只在配置解析
/// 相关路径出现，没有全量接线。
#[derive(Debug)]
pub enum CliError {
    Usage(String),        // exit 2：unknown command/option、缺参、数值范围
    PeerRejected(String), // exit 3：对端 BUSY/untrusted/版本不兼容
    // exit 4：配置解析失败、白名单不含落点。配置路径目前统一走 Io(1)，
    // 保留变体是为了将来给「配置错」一个独立退出码，不破坏调用方映射表。
    #[allow(dead_code)]
    Config(String), // exit 4：配置解析失败、白名单不含落点
    Io(io::Error), // exit 1：其余运行错误
}

impl CliError {
    pub fn exit_code(&self) -> i32 {
        match self {
            CliError::Usage(_) => 2,
            CliError::PeerRejected(_) => 3,
            CliError::Config(_) => 4,
            CliError::Io(_) => 1,
        }
    }

    pub fn message(&self) -> String {
        match self {
            CliError::Usage(m) | CliError::PeerRejected(m) | CliError::Config(m) => m.clone(),
            CliError::Io(e) => e.to_string(),
        }
    }
}

impl From<io::Error> for CliError {
    fn from(e: io::Error) -> Self {
        CliError::Io(e)
    }
}

/// 把「对端拒绝」类错误识别成 exit 3，其余仍按运行错误（exit 1）。
/// 为什么需要：untrusted / 配对码错 / 版本不兼容 / BUSY 都是**重试没用**的永久拒绝，
/// 脚本靠 exit 1 分不清它和「网络抖动」，只能盲目重试。识别依据是接收端在 Busy/Rejected
/// 里带的 reason 文本（session.rs 里统一以 "receiver is busy: " / "receiver rejected" 开头）。
pub fn classify_peer_rejection(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    const MARKERS: &[&str] = &[
        "receiver is busy",
        "receiver rejected",
        "untrusted",
        "version mismatch",
        "版本不兼容",
        "pair code",
        "配对码",
    ];
    MARKERS.iter().any(|k| m.contains(k))
}

/// 把任意错误消息包装成合适的分类：对端拒绝 → 3，其余 → 1。
pub fn from_peer_or_io(msg: String) -> CliError {
    if classify_peer_rejection(&msg) {
        CliError::PeerRejected(msg)
    } else {
        CliError::Io(io::Error::other(msg))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_are_stable() {
        assert_eq!(CliError::Usage("x".into()).exit_code(), 2);
        assert_eq!(CliError::PeerRejected("x".into()).exit_code(), 3);
        assert_eq!(CliError::Config("x".into()).exit_code(), 4);
        assert_eq!(CliError::Io(io::Error::other("x")).exit_code(), 1);
    }
}
