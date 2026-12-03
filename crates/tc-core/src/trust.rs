//! v0.5.4 信任库：JSONL 事件流，只追加、不删行。
//! 为什么用事件流而不是整表重写：撤销要留痕、误撤可以再批准恢复；
//! daemon 与 CLI 同时改同一文件时各自只追加自己的那一行，不会互相覆盖。
//! 撤销必须立刻生效：每次查询前 stat 文件，变了就重放，不依赖重启。

use crate::queue::now_secs;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const TRUST_FILE: &str = "trust.jsonl";

/// 一次信任变更。`denied` 是 P2 预留的拒绝记录，只用于「待确认」展示，不影响信任状态。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrustEvent {
    pub ts: i64,
    /// add | rename | revoke（P2 起允许 denied）
    pub op: String,
    pub fp: String,
    #[serde(default)]
    pub alias: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub platform: String,
    /// manual | pair-code | open
    #[serde(default)]
    pub by: String,
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TrustedPeer {
    pub fp: String,
    pub alias: String,
    pub name: String,
    pub platform: String,
    pub first_seen: i64,
    pub added_by: String,
    pub last_ts: i64,
}

struct Inner {
    peers: BTreeMap<String, TrustedPeer>,
    /// P2 起记录被门禁拒绝的尝试，供管理页「待确认」展示。
    /// 只保留每个指纹最近一次，避免同一台设备反复重试把列表刷爆。
    denied: BTreeMap<String, TrustEvent>,
    /// 上次回放时的 (mtime 纳秒, 文件长度)。
    /// daemon 常驻期间别的进程（CLI / 管理页）改了文件，靠它发现并重放。
    stamp: Option<(u128, u64)>,
    bad_lines: u64,
    /// 已消费到的文件字节偏移：增量重放只读这之后新追加的行，避免每次落盘都整份重放。
    offset: u64,
}

pub struct TrustStore {
    path: PathBuf,
    inner: Mutex<Inner>,
    /// 每个指纹最近一次「落盘」denied 的时间。未信任设备可反复触发拒绝，
    /// 若每次都追加一行，trust.jsonl 会被刷到很大；这里按指纹做落盘节流，
    /// 内存里的「待确认」列表仍每次更新，只是不再无脑写盘。
    denied_throttle: Mutex<BTreeMap<String, i64>>,
    /// 全局落盘配额：(窗口起点, 窗口内已写行数)。换证书就能换指纹，只按指纹节流挡不住刷盘。
    denied_global: Mutex<(i64, u32)>,
}

impl TrustStore {
    /// 只记住路径，不建目录：没有信任记录时不该在磁盘上凭空多出一个空文件。
    pub fn new(dir: &Path) -> Self {
        Self {
            path: dir.join(TRUST_FILE),
            inner: Mutex::new(Inner {
                peers: BTreeMap::new(),
                denied: BTreeMap::new(),
                stamp: None,
                bad_lines: 0,
                offset: 0,
            }),
            denied_throttle: Mutex::new(BTreeMap::new()),
            denied_global: Mutex::new((0, 0)),
        }
    }

    /// 全局配额：5 分钟窗口内最多落盘 200 条 denied。
    /// 正常家用局域网一天也不会有几条；超出的只留在内存的「待确认」里。
    fn denied_global_allow(&self) -> bool {
        const WINDOW: i64 = 300;
        const MAX_PER_WINDOW: u32 = 200;
        let now = now_secs();
        let mut g = self.denied_global.lock().unwrap_or_else(|e| e.into_inner());
        if now.saturating_sub(g.0) >= WINDOW {
            *g = (now, 0);
        }
        if g.1 >= MAX_PER_WINDOW {
            return false;
        }
        g.1 += 1;
        true
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 当前信任表。每次调用都先同步文件，保证 CLI 与管理页看到同一份状态。
    pub fn list(&self) -> io::Result<Vec<TrustedPeer>> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.reload_locked(&mut g)?;
        let mut out: Vec<TrustedPeer> = g.peers.values().cloned().collect();
        // 展示按别名排序，别名相同再按指纹，保证两边顺序稳定
        out.sort_by(|a, b| a.alias.cmp(&b.alias).then_with(|| a.fp.cmp(&b.fp)));
        Ok(out)
    }

    pub fn is_trusted(&self, fp: &str) -> io::Result<bool> {
        let fp = normalize_fp(fp)?;
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.reload_locked(&mut g)?;
        Ok(g.peers.contains_key(&fp))
    }

    pub fn get(&self, fp: &str) -> io::Result<Option<TrustedPeer>> {
        let fp = normalize_fp(fp)?;
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.reload_locked(&mut g)?;
        Ok(g.peers.get(&fp).cloned())
    }

    /// 被门禁拒绝、仍未被批准的来源设备。已批准的不再显示，撤销后重新出现。
    pub fn pending(&self) -> io::Result<Vec<TrustEvent>> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.reload_locked(&mut g)?;
        let mut out: Vec<TrustEvent> = g
            .denied
            .values()
            .filter(|e| !g.peers.contains_key(&e.fp))
            .cloned()
            .collect();
        // 最近的尝试排前面；页面只展示一屏，不需要全量
        out.sort_by_key(|e| std::cmp::Reverse(e.ts));
        out.truncate(50);
        Ok(out)
    }

    /// 记录一次被拒绝的会话尝试，只追加，不改变信任状态。
    /// 没有指纹（旧端无证书）时调用方不应调用本方法：没有可批准的对象。
    pub fn record_denied(
        &self,
        fp: &str,
        name: &str,
        platform: &str,
        note: &str,
    ) -> io::Result<()> {
        let fp = normalize_fp(fp)?;
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.reload_locked(&mut g)?;
        // name/platform 直接来自对端 HELLO，未截断时一条 64 KiB 的首包就能往 trust.jsonl
        // 写 64 KiB；换指纹重试即可把文件刷爆（每个新指纹都能绕过节流）。
        let ev = TrustEvent {
            ts: now_secs(),
            op: "denied".into(),
            fp: fp.clone(),
            alias: String::new(),
            name: clip(name, 128),
            platform: clip(platform, 64),
            by: "gate".into(),
            note: note.to_string(),
        };
        // 落盘节流：同一指纹 5 分钟内只写一行，避免未信任设备反复重试把 trust.jsonl 刷爆。
        // 内存里的「待确认」仍每次更新，展示不受影响。
        //
        // 顺序：先查节流（只读）→ 再查全局配额 → 最后才记节流位置。
        // 记位置必须放在两道闸都通过之后：攻击者每次换一张自签证书就是新指纹，
        // 若先 insert 再查配额，节流表会被无限撑大（远程内存耗尽）。
        let now = ev.ts;
        let throttled = {
            let mut thr = self
                .denied_throttle
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            // 顺手清理过期条目并强制上限：这张表同样是对端可触发的内存面。
            thr.retain(|_, t| now.saturating_sub(*t) < 300);
            if thr.len() >= MAX_THROTTLE_ENTRIES {
                // 只会在被大量不同指纹攻击时发生；清空只影响节流精度，不影响安全结论
                thr.clear();
            }
            matches!(thr.get(&fp), Some(&t) if now.saturating_sub(t) < 300)
        };
        if throttled {
            g.denied.insert(fp, ev);
            prune_denied(&mut g, MAX_DENIED_IN_MEMORY);
            return Ok(());
        }
        // 文件总量闸：denied 是审计用的，不该无限增长把应用数据卷填满
        // （攻击者用 200 张证书每 5 分钟一刷，约 20 MB/天，且没有自然清理）。
        // 超过上限后只保留内存里的「待确认」，并告警一次。
        const MAX_TRUST_FILE_BYTES: u64 = 32 * 1024 * 1024;
        let file_len = fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        if file_len > MAX_TRUST_FILE_BYTES {
            static WARNED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                eprintln!(
                    "WARN: {} 已超过 {} MiB，拒绝记录只保留在内存里（不影响信任判定；可人工归档该文件）",
                    self.path.display(),
                    MAX_TRUST_FILE_BYTES / 1024 / 1024
                );
            }
            g.denied.insert(fp, ev);
            prune_denied(&mut g, MAX_DENIED_IN_MEMORY);
            return Ok(());
        }
        if !self.denied_global_allow() {
            g.denied.insert(fp, ev);
            prune_denied(&mut g, MAX_DENIED_IN_MEMORY);
            return Ok(());
        }
        // 确定要写盘了，才记节流位置
        self.denied_throttle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(fp.clone(), now);
        append_line(&self.path, &ev)?;
        force_reload(&self.path, &mut g)
    }

    /// 批准即追加一条 add。重复批准是幂等的：不重置 first_seen，只补空缺字段。
    pub fn approve(
        &self,
        fp: &str,
        alias: &str,
        name: &str,
        platform: &str,
        by: &str,
    ) -> io::Result<TrustedPeer> {
        let fp = normalize_fp(fp)?;
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.reload_locked(&mut g)?;
        let ev = TrustEvent {
            ts: now_secs(),
            op: "add".into(),
            fp: fp.clone(),
            alias: alias.trim().to_string(),
            name: name.to_string(),
            platform: platform.to_string(),
            by: if by.trim().is_empty() {
                "manual".into()
            } else {
                by.trim().to_string()
            },
            note: String::new(),
        };
        append_line(&self.path, &ev)?;
        // 刚写完不能依赖 mtime 精度判断有没有变，直接强制重放
        force_reload(&self.path, &mut g)?;
        Ok(g.peers.get(&fp).cloned().unwrap_or(TrustedPeer {
            fp,
            alias: alias.trim().to_string(),
            name: name.to_string(),
            platform: platform.to_string(),
            first_seen: ev.ts,
            added_by: ev.by.clone(),
            last_ts: ev.ts,
        }))
    }

    /// 撤销只追加事件。本来就不在表里时返回 false，不写无意义的撤销行。
    pub fn revoke(&self, fp: &str, by: &str, note: &str) -> io::Result<bool> {
        let fp = normalize_fp(fp)?;
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.reload_locked(&mut g)?;
        if !g.peers.contains_key(&fp) {
            return Ok(false);
        }
        let ev = TrustEvent {
            ts: now_secs(),
            op: "revoke".into(),
            fp: fp.clone(),
            alias: String::new(),
            name: String::new(),
            platform: String::new(),
            by: if by.trim().is_empty() {
                "manual".into()
            } else {
                by.trim().to_string()
            },
            note: note.to_string(),
        };
        append_line(&self.path, &ev)?;
        force_reload(&self.path, &mut g)?;
        Ok(!g.peers.contains_key(&fp))
    }

    pub fn rename(&self, fp: &str, alias: &str) -> io::Result<bool> {
        let fp = normalize_fp(fp)?;
        let alias = alias.trim();
        if alias.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "alias is empty",
            ));
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.reload_locked(&mut g)?;
        if !g.peers.contains_key(&fp) {
            return Ok(false);
        }
        let ev = TrustEvent {
            ts: now_secs(),
            op: "rename".into(),
            fp,
            alias: alias.chars().take(64).collect(),
            name: String::new(),
            platform: String::new(),
            by: "manual".into(),
            note: String::new(),
        };
        append_line(&self.path, &ev)?;
        force_reload(&self.path, &mut g)?;
        Ok(true)
    }

    /// 坏行数量：只用于日志/排障，说明「有行没读进来」，不影响其余记录。
    pub fn bad_lines(&self) -> io::Result<u64> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.reload_locked(&mut g)?;
        Ok(g.bad_lines)
    }

    fn reload_locked(&self, g: &mut Inner) -> io::Result<()> {
        let cur = file_stamp(&self.path)?;
        if cur == g.stamp {
            return Ok(());
        }
        // reload_incremental 自己会取一次 stamp 并写入 g.stamp；不要再用这里的旧 cur
        // 覆盖（两次取戳之间有写入的话，会把 stamp 退回去，下次白白重读一遍）。
        reload_incremental(&self.path, g)?;
        Ok(())
    }
}

/// 强制增量重放：自己刚写过文件，不能指望文件系统时间戳立刻变化。
fn force_reload(path: &Path, g: &mut Inner) -> io::Result<()> {
    reload_incremental(path, g)
}

/// 按文件偏移增量重放：只读上次之后新追加的完整行。
///
/// 之前每次 record_denied 都整份 `read_to_string` + 逐行解析（O(文件大小)，且全程持
/// `inner` 锁）。攻击者把 trust.jsonl 刷大之后，每次落盘都要重放整文件，新会话的
/// `is_trusted` 和管理页查询全被堵在锁后面 —— daemon 表现为越来越慢直到卡死。
fn reload_incremental(path: &Path, g: &mut Inner) -> io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let stamp = file_stamp(path)?;
    let len = match fs::metadata(path) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
        Err(e) => return Err(e),
    };
    // len < offset：被截断；len == offset：被等长覆盖/重写（外部编辑器、恢复备份）。
    // 两种都不能再按偏移增量读，只能从头重建；否则等长覆盖时前缀事件全部不生效
    // （例如用更长的备份恢复被清空的当前文件，旧信任会一直残留）。
    if len <= g.offset && g.offset > 0 {
        g.offset = 0;
        g.peers.clear();
        g.denied.clear();
        g.bad_lines = 0;
    }
    if len > g.offset {
        let mut f = fs::File::open(path)?;
        f.seek(SeekFrom::Start(g.offset))?;
        let mut buf = Vec::new();
        f.take(len - g.offset).read_to_end(&mut buf)?;
        // 偏移必须按**原始字节**推进：文件里若有非法 UTF-8（历史被外部改坏），
        // from_utf8_lossy 会把每个坏字节换成 3 字节的 U+FFFD，按 lossy 字符串长度累加
        // 会让 offset 越过真实文件末尾，之后新追加的内容全部被跳过。
        let mut consumed = 0u64;
        for chunk in buf.split_inclusive(|b| *b == b'\n') {
            if chunk.last() != Some(&b'\n') {
                break; // 末尾半行：留给下一轮
            }
            let line = String::from_utf8_lossy(&chunk[..chunk.len() - 1]);
            apply_line(g, line.trim_end_matches('\r'));
            consumed += chunk.len() as u64;
        }
        g.offset += consumed;
    }
    prune_denied(g, MAX_DENIED_IN_MEMORY);
    g.stamp = stamp;
    Ok(())
}

/// 应用一行事件（增量重放与全量重放共用）。
fn apply_line(g: &mut Inner, line: &str) {
    let line = line.trim();
    if line.is_empty() {
        return;
    }
    match serde_json::from_str::<TrustEvent>(line) {
        // 手工编辑出错、旧版本写的坏行：跳过并计数，绝不能让整张表读废
        Ok(mut ev) => {
            if ev.op == "denied" {
                match normalize_fp(&ev.fp) {
                    Ok(fp) => {
                        ev.fp = fp.clone();
                        let keep_new = g
                            .denied
                            .get(&fp)
                            .map(|old: &TrustEvent| old.ts <= ev.ts)
                            .unwrap_or(true);
                        if keep_new {
                            g.denied.insert(fp, ev);
                        }
                    }
                    Err(_) => g.bad_lines += 1,
                }
                return;
            }
            if !apply(&mut g.peers, &ev) {
                g.bad_lines += 1;
            }
        }
        Err(_) => g.bad_lines += 1,
    }
}

fn apply(map: &mut BTreeMap<String, TrustedPeer>, ev: &TrustEvent) -> bool {
    // 必须用 normalize_fp 而不是简单 lowercase：查询侧会去掉 `:` 与空格并校验 64 位 hex，
    // 手工/旧格式写入的 `aa:bb:...` 若原样入库，is_trusted 永远查不到（批准无效），
    // 更糟的是 revoke 删不掉规范键 —— 设备会继续被信任。
    let Ok(fp) = normalize_fp(&ev.fp) else {
        return false;
    };
    match ev.op.as_str() {
        "add" => {
            let e = map.entry(fp.clone()).or_insert_with(|| TrustedPeer {
                fp: fp.clone(),
                alias: String::new(),
                name: String::new(),
                platform: String::new(),
                first_seen: ev.ts,
                added_by: String::new(),
                last_ts: ev.ts,
            });
            if !ev.alias.trim().is_empty() {
                e.alias = ev.alias.trim().chars().take(64).collect();
            }
            if !ev.name.is_empty() {
                e.name = ev.name.clone();
            }
            if !ev.platform.is_empty() {
                e.platform = ev.platform.clone();
            }
            if !ev.by.is_empty() {
                e.added_by = ev.by.clone();
            }
            e.last_ts = ev.ts;
            true
        }
        // 改名只动别名，未知指纹的 rename 直接忽略（不能凭一条改名事件就造出信任项）
        "rename" => {
            if let Some(e) = map.get_mut(&fp) {
                if !ev.alias.trim().is_empty() {
                    e.alias = ev.alias.trim().chars().take(64).collect();
                    e.last_ts = ev.ts;
                }
            }
            true
        }
        "revoke" => {
            map.remove(&fp);
            true
        }
        // P2 才写入；即使读到也绝不能当成放行依据
        "denied" => true,
        _ => false,
    }
}

/// 对端可控字符串入库前截断：只保留前 `max` 个字符。
fn clip(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// 内存里「待确认」最多留这么多条：每个新指纹一条，攻击者换自签证书就能无限刷。
const MAX_DENIED_IN_MEMORY: usize = 200;
/// 节流表硬上限（每个指纹一条）。对端换证书就能产生新指纹，不设上限就是内存放大器。
const MAX_THROTTLE_ENTRIES: usize = 4096;

fn prune_denied(g: &mut Inner, max: usize) {
    if g.denied.len() <= max {
        return;
    }
    // 不能按 ts 取 cutoff 再 retain：同一秒内的事件 ts 全相同，cutoff 会等于该 ts，
    // retain 一条都删不掉（批量攻击时内存仍然无限涨）。这里按 (ts, key) 排序后精确截断。
    let mut items: Vec<(i64, String)> = g.denied.iter().map(|(k, e)| (e.ts, k.clone())).collect();
    items.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    for (_, k) in items.into_iter().skip(max) {
        g.denied.remove(&k);
    }
}

fn append_line(path: &Path, ev: &TrustEvent) -> io::Result<()> {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p)?;
    }
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    let line = serde_json::to_string(ev).map_err(|e| io::Error::other(e.to_string()))?;
    // 正文与换行拼成一个缓冲区，一次 write_all 落盘：O_APPEND 只保单次 write 原子，
    // writeln! 拆成正文+\n 两次 write，并发追加会把别的行插进中间，整行 JSON 被拼坏。
    f.write_all(format!("{line}\n").as_bytes())?;
    f.flush()
}

fn file_stamp(path: &Path) -> io::Result<Option<(u128, u64)>> {
    match fs::metadata(path) {
        Ok(m) => {
            let mtime = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            Ok(Some((mtime, m.len())))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// 指纹统一小写、去掉冒号与空格；长度必须是 64 位十六进制。
/// 不做前缀匹配：宁可明确报错，也不能让「看起来像」的指纹误放行。
fn normalize_fp(text: &str) -> io::Result<String> {
    let s: String = text
        .trim()
        .chars()
        .filter(|c| *c != ':' && *c != ' ')
        .collect::<String>()
        .to_ascii_lowercase();
    if s.len() != 64 || !s.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "fingerprint must be 64 hex characters",
        ));
    }
    Ok(s)
}

/// 解析信任库目录，优先级：`--identity` > 配置文件里的 `identity_dir` > 平台默认。
/// 必须优先跟 daemon 用同一个 identity_dir，否则会出现「命令成功但管理页看不到」的陷阱。
/// `config` 为 None 时看当前目录的 config.toml；显式给了却读不到则报错，不悄悄换目录。
pub fn resolve_identity_dir(identity: Option<&Path>, config: Option<&Path>) -> io::Result<PathBuf> {
    if let Some(d) = identity {
        return Ok(d.to_path_buf());
    }
    let cfg_path = config
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("config.toml"));
    match crate::daemon::Config::load(&cfg_path)? {
        Some(c) => Ok(c.identity_dir),
        None => {
            if config.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("找不到配置文件 {}", cfg_path.display()),
                ));
            }
            Ok(default_identity_dir())
        }
    }
}

/// 信任库默认目录，与 `tc send` 的历史目录同一套约定：TC_HOME 优先（验证脚本靠它隔离）。
pub fn default_identity_dir() -> PathBuf {
    if let Ok(v) = std::env::var("TC_HOME") {
        if !v.trim().is_empty() {
            return PathBuf::from(v).join("identity");
        }
    }
    platform_default().unwrap_or_else(|| PathBuf::from("identity"))
}

#[cfg(windows)]
fn platform_default() -> Option<PathBuf> {
    std::env::var("LOCALAPPDATA")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(|v| PathBuf::from(v).join("tongchuan").join("identity"))
}

#[cfg(not(windows))]
fn platform_default() -> Option<PathBuf> {
    std::env::var("HOME")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(|v| PathBuf::from(v).join(".local/share/tongchuan/identity"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    /// daemon 与 CLI 同时追加 trust.jsonl：每行必须是完整 JSON，回放一条不丢、坏行为 0。
    /// writeln! 把正文和换行拆成两次 write，O_APPEND 只保单次原子，这里专测这个交错。
    #[test]
    fn concurrent_append_keeps_every_event_intact() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("tc-trust-append-{unique}"));
        let path = dir.join(TRUST_FILE);
        let threads = 16usize;
        let per_thread = 300usize;
        let total = threads * per_thread;

        let mut handles = Vec::new();
        for t in 0..threads {
            let path = path.clone();
            handles.push(thread::spawn(move || {
                for i in 0..per_thread {
                    let n = t * per_thread + i;
                    let ev = TrustEvent {
                        ts: 1_700_000_000 + n as i64,
                        op: "add".into(),
                        fp: format!("{n:064x}"),
                        alias: format!("并发设备-{t}-{i}"),
                        name: String::new(),
                        platform: String::new(),
                        by: "test".into(),
                        note: String::new(),
                    };
                    append_line(&path, &ev).unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        let text = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), total, "并发追加不能丢行");
        for (i, line) in lines.iter().enumerate() {
            assert!(
                serde_json::from_str::<TrustEvent>(line).is_ok(),
                "第 {i} 行不是完整 JSON，被别的写入插坏了：{line}"
            );
        }
        let store = TrustStore::new(&dir);
        assert_eq!(store.bad_lines().unwrap(), 0, "回放不应出现坏行");
        assert_eq!(store.list().unwrap().len(), total, "回放后事件条数应完整");
    }
    /// 手工/旧格式写入的带冒号指纹必须按规范化键入库：否则 add 查不到（批准无效），
    /// revoke 更删不掉规范键 —— 设备会继续被信任。
    #[test]
    fn colon_formatted_fingerprint_is_normalized_on_apply() {
        let dir = std::env::temp_dir().join(format!("tc-trust-colon-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = TrustStore::new(&dir);
        let fp = "aa:bb:cc:dd:ee:ff:00:11:22:33:44:55:66:77:88:99:aa:bb:cc:dd:ee:ff:00:11:22:33:44:55:66:77:88:99";
        store.approve(fp, "", "设备", "windows", "manual").unwrap();
        // 查询侧用的是规范化键（不带冒号）：批准必须能查到
        assert!(store.is_trusted(fp).unwrap(), "带冒号格式批准后必须能查到");
        store.revoke(fp, "manual", "测试").unwrap();
        assert!(!store.is_trusted(fp).unwrap(), "revoke 也必须按规范键生效");
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// 换指纹（换自签证书）刷 denied 时，节流表必须有硬上限，不能成为内存放大器。
    #[test]
    fn denied_throttle_is_bounded_under_fingerprint_churn() {
        let dir = std::env::temp_dir().join(format!("tc-trust-churn-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = TrustStore::new(&dir);
        // 5000 个不同指纹，每个都触发一次 denied
        for i in 0..5000u32 {
            let fp = format!("{:064x}", i);
            let _ = store.record_denied(&fp, "dev", "linux", "test");
        }
        let thr_len = store
            .denied_throttle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        assert!(
            thr_len <= MAX_THROTTLE_ENTRIES,
            "节流表必须有上限，实际 {thr_len}"
        );
        let denied_len = store
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .denied
            .len();
        assert!(
            denied_len <= MAX_DENIED_IN_MEMORY,
            "内存里的待确认表也必须有上限，实际 {denied_len}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// 增量重放：另一个实例追加的 add/revoke 必须被读到；文件被截断后要能从头重建。
    #[test]
    fn incremental_reload_picks_up_external_writes_and_handles_truncation() {
        let dir = std::env::temp_dir().join(format!("tc-trust-incr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = TrustStore::new(&dir);
        let b = TrustStore::new(&dir);
        let fp = format!("{:064x}", 7);
        a.approve(&fp, "手机", "dev", "linux", "manual").unwrap();
        // b 之前没读过文件，第一次查询会全量读入
        assert!(b.is_trusted(&fp).unwrap(), "b 应读到 a 写入的信任");
        // a 撤销后，b 的增量重放必须看到
        a.revoke(&fp, "manual", "test").unwrap();
        assert!(!b.is_trusted(&fp).unwrap(), "b 应看到撤销");
        // 再批准 → 再撤销，多轮增量读
        for _ in 0..3 {
            a.approve(&fp, "", "dev", "linux", "manual").unwrap();
            assert!(b.is_trusted(&fp).unwrap());
            a.revoke(&fp, "manual", "test").unwrap();
            assert!(!b.is_trusted(&fp).unwrap());
        }
        // 文件被截断：b 必须从头重建，而不是抱着旧 offset
        std::fs::write(dir.join(TRUST_FILE), b"").unwrap();
        assert!(!b.is_trusted(&fp).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// 文件里存在非法 UTF-8 字节时，增量重放的 offset 必须按原始字节推进：
    /// 按 lossy 字符串长度累加会越过真实文件末尾，之后追加的事件全被跳过。
    #[test]
    fn incremental_replay_survives_non_utf8_bytes() {
        let dir = std::env::temp_dir().join(format!("tc-trust-lossy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(TRUST_FILE);
        let fp = format!("{:064x}", 9);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"{\"op\":\"add\",\"fp\":\"\xff\xfe\"}\n");
        bytes.extend_from_slice(
            format!(
                "{{\"op\":\"add\",\"fp\":\"{fp}\",\"alias\":\"x\",\"name\":\"n\",\"platform\":\"linux\",\"by\":\"manual\",\"ts\":1}}\n"
            )
            .as_bytes(),
        );
        std::fs::write(&path, &bytes).unwrap();
        let a = TrustStore::new(&dir);
        assert!(a.is_trusted(&fp).unwrap(), "坏字节之后的有效行必须被读到");
        // 再追加一条撤销，offset 必须落在真实末尾（而不是被 lossy 撑大后跳过）
        a.revoke(&fp, "manual", "test").unwrap();
        assert!(!a.is_trusted(&fp).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// 等长覆盖（外部编辑器同长度重写、从备份恢复）：stamp 变了但长度没变，
    /// 也必须从头重建，否则旧信任一直残留。
    #[test]
    fn equal_length_rewrite_triggers_full_rebuild() {
        let dir = std::env::temp_dir().join(format!("tc-trust-eqlen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = TrustStore::new(&dir);
        let fp = format!("{:064x}", 11);
        a.approve(&fp, "x", "dev", "linux", "manual").unwrap();
        assert!(a.is_trusted(&fp).unwrap());
        // 用一条等长的事件行整份覆盖：把 add 换成同长度指纹的 denied（长度相同）
        let path = dir.join(TRUST_FILE);
        let orig_len = std::fs::metadata(&path).unwrap().len();
        let fp2 = format!("{:064x}", 12);
        // 必须是**合法**事件（带 ts），否则重建后只会 bad_lines+1，
        // 用例就只验证了「内存被清空」而没验证「新内容被重放」。
        let mut line = format!(
            "{{\"ts\":1,\"op\":\"denied\",\"fp\":\"{fp2}\",\"alias\":\"\",\"name\":\"n\",\"platform\":\"l\",\"by\":\"g\",\"note\":\"\"}}"
        );
        // 补/截到与原文件等长（含换行）
        let target = orig_len as usize - 1;
        if line.len() < target {
            line.push_str(&" ".repeat(target - line.len()));
        }
        line.truncate(target);
        std::fs::write(&path, format!("{line}\n")).unwrap();
        // 直接模拟「外部改文件后 stamp 变化」，不依赖 mtime 精度（部分文件系统只有秒级，
        // 同一 tick 内重写检测不到，那是文件系统限制，不是被测的重建逻辑）。
        {
            let mut g = a.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.stamp = None;
        }
        assert!(
            !a.is_trusted(&fp).unwrap(),
            "等长覆盖后旧信任必须消失（需要从头重建）"
        );
        // 重建后新行必须被真正重放（而不是只有 bad_lines+1）
        {
            let g = a.inner.lock().unwrap_or_else(|e| e.into_inner());
            assert!(
                g.denied.contains_key(&fp2),
                "重建后等长覆盖里的 denied 事件必须被解析并应用"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
