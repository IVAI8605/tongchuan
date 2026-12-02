//! 10 分钟待发队列：对方不在线时先把任务存盘，上线后用 tc flush 补发。
//! 过期任务只「不再列出」，文件一律保留——用户数据和审计记录都不彻底删除。

use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEFAULT_WINDOW_MINUTES: i64 = 10;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueuedTask {
    pub id: String,
    pub to: String,
    pub paths: Vec<PathBuf>,
    pub created_at: i64,
    /// TLS 目标指纹；明文任务为 None
    pub fingerprint: Option<String>,
    pub identity_dir: Option<PathBuf>,
    pub pair_code: Option<String>,
    /// v0.16：入队时选的接收落点；旧队列文件没有这个键，按默认落点补发
    #[serde(default)]
    pub dest_id: Option<String>,
}

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub fn save(dir: &Path, task: &QueuedTask) -> io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let path = dir.join(format!("{}.json", task.id));
    let body = serde_json::to_vec_pretty(task).map_err(|e| io::Error::other(e.to_string()))?;
    // 原子落盘：先写临时文件再 rename。直接 fs::write 时若掉电/被杀会留半截 JSON，
    // pending() 会把它当损坏任务静默跳过——用户以为已入队、稍后会自动补发，实际永远不会补发。
    let tmp = dir.join(format!(".{}.json.tmp-{}", task.id, std::process::id()));
    {
        use std::io::Write;
        let mut f = fs::File::create(&tmp)?;
        f.write_all(&body)?;
        // rename 只保证名字换了；掉电时 tmp 内容可能还没落盘，会留下空/半截任务文件，
        // pending() 把它当损坏静默跳过 —— 用户以为已入队，实际永远不补发。
        f.sync_all()?;
    }
    // 队列文件可能含 pair_code（临时配对凭据），别用默认 0644。收紧到 0600（仅属主可读写）。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    match fs::rename(&tmp, &path) {
        Ok(()) => Ok(path),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// 只返回「未过期且未完成」的任务。过期和已完成的 JSON 都留在磁盘上。
pub fn pending(dir: &Path, window_minutes: i64) -> io::Result<Vec<(PathBuf, QueuedTask)>> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let now = now_secs();
    // 饱和运算：窗口分钟数来自配置，写成极大值或负数时 `now - window*60` 会溢出并在
    // debug 构建里 panic。溢出时按最宽松处理（把所有未完成任务都列出），宁可多补发也不崩。
    let cutoff = now.saturating_sub(window_minutes.saturating_mul(60));
    let mut out = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if done_marker(&path).exists() {
            continue;
        }
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(_) => continue,
        };
        let task: QueuedTask = match serde_json::from_slice(&bytes) {
            Ok(t) => t,
            Err(_) => continue, // 损坏的任务不影响其它任务
        };
        if task.created_at >= cutoff {
            out.push((path, task));
        }
    }
    out.sort_by_key(|a| a.1.created_at);
    Ok(out)
}

fn done_marker(task_path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.done", task_path.to_string_lossy()))
}

pub fn mark_done(task_path: &Path) -> io::Result<()> {
    fs::write(done_marker(task_path), now_secs().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(age_secs: i64) -> QueuedTask {
        QueuedTask {
            id: format!("t{}", age_secs),
            to: "127.0.0.1:53318".into(),
            paths: vec![],
            created_at: now_secs() - age_secs,
            fingerprint: None,
            identity_dir: None,
            pair_code: None,
            dest_id: None,
        }
    }

    #[test]
    fn expired_and_done_tasks_are_filtered_but_files_remain() {
        let dir = std::env::temp_dir().join(format!("tc-queue-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let fresh = task(0);
        let old = task(11 * 60);
        let p_fresh = save(&dir, &fresh).unwrap();
        let p_old = save(&dir, &old).unwrap();

        let list = pending(&dir, DEFAULT_WINDOW_MINUTES).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].1.id, fresh.id);

        mark_done(&p_fresh).unwrap();
        assert!(pending(&dir, DEFAULT_WINDOW_MINUTES).unwrap().is_empty());
        // 文件一个都没删
        assert!(p_fresh.exists());
        assert!(p_old.exists());
    }

    /// 窗口分钟数写成极大值或负数时不能溢出 panic：极大窗口把未完成任务全列出，负数窗口按原语义过滤。
    #[test]
    fn extreme_window_minutes_do_not_overflow() {
        let dir = std::env::temp_dir().join(format!("tc-queue-overflow-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let fresh = task(0);
        let old = task(11 * 60);
        save(&dir, &fresh).unwrap();
        save(&dir, &old).unwrap();

        // i64::MAX 分钟会把 cutoff 压到下界，未完成任务都应被列出而不是崩溃
        let list = pending(&dir, i64::MAX).unwrap();
        assert_eq!(list.len(), 2);

        // 负数窗口维持旧语义（cutoff 落在未来，全部过滤），同样不应 panic
        assert!(pending(&dir, -5).unwrap().is_empty());
    }
}
