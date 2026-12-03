use std::path::{Component, Path, PathBuf};

// Windows 非法字符；POSIX 只禁 '/'，这里按三端交集从严处理，避免文件在设备间再拷贝时被改名。
const ILLEGAL_CHARS: &[char] = &['<', '>', ':', '"', '/', '\\', '|', '?', '*'];

// Windows 保留设备名，带扩展名也算（con.txt 同样非法），所以按点号前的词干判断。
const RESERVED_NAMES: &[&str] = &[
    "con", "prn", "aux", "nul", "conin$", "conout$", "com1", "com2", "com3", "com4", "com5",
    "com6", "com7", "com8", "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8",
    "lpt9",
];

const MAX_SEGMENT_LEN: usize = 255; // ext4 / APFS / NTFS 的通用上限
                                    // 单条相对路径总长上限。三端交集：Windows MAX_PATH 260 去掉前缀/结尾余量，
                                    // 留 240 字节给相对部分。深路径发到 Windows 会创建失败，发送前就拒绝并提示。
const MAX_REL_PATH_BYTES: usize = 240;

/// 把对端给的相对路径逐段清洗。
/// 遇到 `..`、绝对路径、盘符、UNC 一律「拒绝」而不是改写：改写会掩盖攻击意图，排查时更难定位。
pub fn sanitize_relative(rel: &str) -> Result<PathBuf, String> {
    if rel.is_empty() {
        return Err("empty relative path".into());
    }
    let bytes = rel.as_bytes();
    if rel.starts_with('/') || rel.starts_with('\\') {
        return Err(format!("absolute path rejected: {rel}"));
    }
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        return Err(format!("drive path rejected: {rel}"));
    }

    let mut out = PathBuf::new();
    let mut total = 0usize;
    for seg in rel.replace('\\', "/").split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(format!("path traversal rejected: {rel}"));
        }
        check_segment(seg)?;
        total += seg.len() + 1; // +1 给分隔符
        if total > MAX_REL_PATH_BYTES {
            return Err(format!(
                "path too long (>{MAX_REL_PATH_BYTES} bytes): {rel}"
            ));
        }
        out.push(seg);
    }
    if out.as_os_str().is_empty() {
        return Err(format!("path has no usable segment: {rel}"));
    }
    Ok(out)
}

fn check_segment(seg: &str) -> Result<(), String> {
    if seg.len() > MAX_SEGMENT_LEN {
        return Err(format!("segment too long: {seg}"));
    }
    if seg.as_bytes().iter().any(|&b| b < 0x20) {
        return Err("control character in segment".into());
    }
    if seg.chars().any(|c| ILLEGAL_CHARS.contains(&c)) {
        return Err(format!("illegal character in segment: {seg}"));
    }
    if seg.ends_with('.') || seg.ends_with(' ') {
        return Err(format!("trailing dot or space: {seg}"));
    }
    // Win32 会把组件里的尾随空格/点当无意义剥掉，`con .txt` 的 stem 是 `con `（带空格），
    // 精确比较会漏。这里先 trim 掉尾部空格再比对，堵住 `con .txt` / `nul .log` 这类绕过。
    // Windows 会接受上标数字设备名（COM¹/COM²/COM³），ch.casefold 后仍是上标，
    // 不在 ASCII 名单里就会放行。这里先把上标 ¹²³ 归一成 1/2/3 再比对。
    let folded: String = seg
        .to_ascii_lowercase()
        .chars()
        .map(|c| match c {
            '\u{00b9}' => '1',
            '\u{00b2}' => '2',
            '\u{00b3}' => '3',
            other => other,
        })
        .collect();
    let stem = folded
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_string();
    if RESERVED_NAMES.contains(&stem.as_str()) {
        return Err(format!("reserved device name: {seg}"));
    }
    Ok(())
}

/// 第二道闸：拼完路径再确认没有越出目标根目录。
/// 单独留这一层，是因为将来若有人改了 sanitize_relative 的规则，落盘处仍有一道独立校验。
pub fn ensure_within(base: &Path, rel: &Path) -> Result<PathBuf, String> {
    for c in rel.components() {
        if !matches!(c, Component::Normal(_)) {
            return Err(format!("non-normal path component: {rel:?}"));
        }
    }
    let joined = base.join(rel);
    if !joined.starts_with(base) {
        return Err(format!("path escapes destination: {rel:?}"));
    }
    // 符号链接防护：词法前缀只能挡住 `../`，挡不住接收根目录下预置的符号链接
    // （例如 `dest/photos -> /etc`，路径 `photos/x` 词法上仍在 dest 下，但落盘会写到 /etc）。
    // 这里把 base 和 joined 最近存在的祖先都解析成真实路径，再确认真实路径没有跳出 base。
    if let Ok(canon_base) = base.canonicalize() {
        let mut probe: PathBuf = joined.clone();
        let real = loop {
            match probe.canonicalize() {
                Ok(cp) => break Some(cp),
                Err(_) => match probe.parent() {
                    Some(p) if !p.as_os_str().is_empty() => probe = p.to_path_buf(),
                    _ => break None,
                },
            }
        };
        if let Some(real) = real {
            if !real.starts_with(&canon_base) {
                return Err(format!("path escapes destination via symlink: {rel:?}"));
            }
        }
    }
    Ok(joined)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_nested_path_passes() {
        let p = sanitize_relative("项目A/src/ui/main.rs").unwrap();
        assert_eq!(p, PathBuf::from("项目A/src/ui/main.rs"));
    }

    #[test]
    fn traversal_and_absolute_paths_are_rejected() {
        assert!(sanitize_relative("../../etc/passwd").is_err());
        assert!(sanitize_relative("a/../b").is_err());
        assert!(sanitize_relative("/etc/passwd").is_err());
        assert!(sanitize_relative("C:\\Windows\\system32").is_err());
        assert!(sanitize_relative("\\\\server\\share").is_err());
    }

    #[test]
    fn windows_reserved_names_and_illegal_chars_are_rejected() {
        assert!(sanitize_relative("con.txt").is_err());
        assert!(sanitize_relative("a:b.txt").is_err());
        assert!(sanitize_relative("a?b.txt").is_err());
        assert!(sanitize_relative("name.").is_err());
    }

    #[test]
    fn dot_segments_are_dropped() {
        assert_eq!(
            sanitize_relative("./a/./b.txt").unwrap(),
            PathBuf::from("a/b.txt")
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_inside_destination_is_rejected() {
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!("tc-pathsafe-symlink-{}", std::process::id()));
        let outside = std::env::temp_dir().join(format!("tc-pathsafe-out-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        // base/link -> outside：词法上 base/link/x 在 base 内，真实路径却跑出 base
        symlink(&outside, base.join("link")).unwrap();
        assert!(ensure_within(&base, Path::new("link/x.txt")).is_err());
        // 正常子路径仍通过
        assert!(ensure_within(&base, Path::new("ok/x.txt")).is_ok());
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn within_check_blocks_escape() {
        let base = Path::new("D:/recv");
        let bad = Path::new("../outside.txt");
        assert!(ensure_within(base, bad).is_err());
        assert!(ensure_within(base, Path::new("ok/a.txt")).is_ok());
    }
}
