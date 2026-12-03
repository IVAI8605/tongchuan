//! v0.3 守护进程的共享状态：TOML 配置、日志、历史、当前会话、已发现设备。
//! 日志和历史都只按时间过滤展示，旧文件/旧行一律保留不删（遵守「不彻底删除任何文件」）。

use crate::queue::now_secs;
use crate::trust::TrustStore;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

/// 日志/历史的默认保留窗口（天）。实际窗口读配置的 `log_days`，这里只是缺省值。
pub const LOG_WINDOW_SECS: i64 = 2 * 24 * 3600;

/// 按配置的 log_days 换算成秒。配置写 0 或负数时退回默认 2 天，
/// 避免「设为 0」把所有日志立刻过滤掉、看起来像日志丢了。
fn log_window_secs(days: i64) -> i64 {
    if days > 0 {
        days.saturating_mul(24 * 3600)
    } else {
        LOG_WINDOW_SECS
    }
}

/// 同目录下的临时文件名（带 pid，避免并发写撞车），用于「写临时文件 + rename」的原子替换。
pub(crate) fn tmp_sibling(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config.toml");
    path.with_file_name(format!(".{name}.tmp-{}", std::process::id()))
}

/// 日志级别与数值的对应：数值越大越啰嗦，写盘判据是「行的级别 <= 当前级别」。
/// 只认这四个值，写错一律按 info 处理（见 DaemonState::new 的告警）。
pub fn log_level_rank(level: &str) -> Option<u8> {
    match level.trim().to_ascii_lowercase().as_str() {
        "error" => Some(0),
        "warn" => Some(1),
        "info" => Some(2),
        "debug" => Some(3),
        _ => None,
    }
}

/// 数值转回可读名字；给启动日志与告警用，避免两处各写一份映射。
pub fn log_level_name(rank: u8) -> &'static str {
    match rank {
        0 => "error",
        1 => "warn",
        3 => "debug",
        _ => "info",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub alias: String,
    /// TLS 传输监听地址
    pub listen: String,
    /// 管理页监听地址
    pub manage: String,
    pub destination: PathBuf,
    pub identity_dir: PathBuf,
    /// 允许写入的目录白名单；destination 必须在其中，否则拒绝启动
    pub allow: Vec<PathBuf>,
    pub pair_code: Option<String>,
    /// 已废弃（v1.6.3）：这个开关从来没接进信任判定，放行只看 trust_mode + 信任表 + 配对码。
    /// 留着只为兼容老配置文件的字段，读写都不再影响行为，管理页也不再展示。
    /// 别重新启用它——要放开陌生设备请改 trust_mode = "open"。
    #[serde(default)]
    pub auto_accept: bool,
    /// 信任策略：closed（默认，只放行信任表内的设备）| open（排障/老设备过渡，切换必须留日志）
    pub trust_mode: String,
    /// 同时处理的会话上限。超出上限的接入会立刻收到 BUSY，而不是排队挂到超时。
    pub max_sessions: usize,
    pub log_dir: PathBuf,
    pub log_days: i64,
    /// 日志级别：error | warn | info（默认） | debug。
    /// 排障时不必改文件，用环境变量 TC_LOG_LEVEL 临时覆盖，进程重启即生效。
    pub log_level: String,
    /// 单个日志文件的大小上限（字节）。超过就把 daemon.log 改名归档、另起一份；0 = 不轮转。
    /// 只改名不删除（规范 #21），归档文件的清理由人工按批次列清单确认。
    pub log_max_bytes: u64,
    pub queue_dir: PathBuf,
    /// 管理页「浏览…」的根目录白名单（v0.13.3）。非空时只列这些目录，且只能在其中浏览；
    /// 空 = 按旧行为列盘符（Windows）或 `/`。NAS 上配好后管理页就不会翻到系统目录。
    pub browse_roots: Vec<PathBuf>,
    /// 单会话的并行数据流数（v0.15）。1 = 关闭；上限 8。
    /// 只在链路单流吃不满时才有收益（典型是 Wi-Fi），有线千兆以上可以按实测调。
    pub streams: usize,
    /// v0.16：可被发送方选择的落点。空 = 只公布默认落点（旧行为）。
    /// 每个 path 都必须落在 allow 内，否则拒绝启动。
    pub destinations: Vec<DestConfig>,
    /// v0.19：接收端哈希缓存（默认关）。开启后，已有文件在「路径 + 大小 + 修改时间」
    /// 三项全对时直接采信缓存里的指纹，不再重读；内容变了但属性没变（如 cp -p 还原）
    /// 会被误判为已存在、跳过不传，所以只作高级开关。
    /// 缓存文件固定放在 config.toml 同目录的 `hash-cache.jsonl`。
    pub hash_cache: bool,
}

/// v0.16：配置里的一个可选落点。id 是发送方唯一能传的东西，name 只用于界面显示。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DestConfig {
    pub id: String,
    pub name: String,
    pub path: PathBuf,
}

impl Default for Config {
    fn default() -> Self {
        let base = PathBuf::from(".");
        Self {
            alias: crate::manifest::local_device().name,
            listen: format!("0.0.0.0:{}", crate::discover::DISCOVERY_PORT),
            manage: format!("0.0.0.0:{}", crate::discover::DEFAULT_MANAGE_PORT),
            destination: base.join("received"),
            identity_dir: base.join("identity"),
            allow: vec![base.join("received")],
            pair_code: None,
            auto_accept: true,
            // 安全默认：closed = 只放行信任表内的设备，陌生发送方需配对/批准后才可写入。
            // 免配对的 open 只作显式选择（自用侧载端或排障），不再作缺省值——缺省免鉴权等于让同网段任何人可写盘。
            trust_mode: "closed".into(),
            // 家用局域网同时投递的通常是两三台设备，4 足够；再多也只是多几个线程
            max_sessions: 4,
            log_dir: base.join("logs"),
            log_days: 2,
            // 默认 info：日常排障够用；debug 会记录每条管理页请求，只在查问题时开
            log_level: "info".into(),
            // 4 MiB：按单条约 150 字节估算约 2.7 万行，家用场景下大约几周一份，够回溯又不占盘
            log_max_bytes: 4 * 1024 * 1024,
            queue_dir: base.join("queue"),
            // 缺省不限制：Windows 直接列盘符，与旧行为一致；NAS 建议显式配置
            browse_roots: Vec::new(),
            // 4 条流：Wi-Fi 上单流通常吃不满链路，4 条实测收益明显；有线链路按需调小
            streams: 4,
            // 默认不公布额外落点：旧配置与旧行为一致
            destinations: Vec::new(),
            // 缓存开启会引入「属性没变就当没变」的漏传风险，默认关，由用户显式打开
            hash_cache: false,
        }
    }
}

impl Config {
    /// 文件不存在时生成默认配置；已存在则只读，避免覆盖用户改过的设置。
    pub fn load_or_create(path: &Path) -> io::Result<Self> {
        if path.exists() {
            let text = fs::read_to_string(path)?;
            return toml::from_str(&text).map_err(|e| io::Error::other(e.to_string()));
        }
        let cfg = Self::default();
        cfg.save(path)?;
        Ok(cfg)
    }

    /// 只读已存在的配置：给 CLI 解析 identity_dir 用。
    /// 不能用 load_or_create——工具命令不该在用户当前目录里顺手新建一个 config.toml。
    pub fn load(path: &Path) -> io::Result<Option<Self>> {
        match fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text)
                .map(Some)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p)?;
        }
        let text = toml::to_string_pretty(self).map_err(|e| io::Error::other(e.to_string()))?;
        // 原子落盘：先写同目录临时文件再 rename 覆盖，避免断电/崩溃时留下半截 TOML，
        // 让守护进程下次启动直接解析失败把自己锁死（load_or_create 不会重建已存在的坏配置）。
        let tmp = tmp_sibling(path);
        fs::write(&tmp, text.as_bytes())?;
        match fs::rename(&tmp, path) {
            Ok(()) => Ok(()),
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                Err(e)
            }
        }
    }

    /// 落点必须在白名单内；这是 NAS 上防止「变成任意写盘入口」的关键一道闸。
    pub fn validate(&self) -> io::Result<()> {
        if self.allow.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "allow list is empty",
            ));
        }
        // 明显写错的数值在启动时就拦下，给一句能照着改的话，
        // 而不是让 daemon 带着 max_sessions=0（所有接入都判忙）跑起来让人摸不着头脑。
        if self.max_sessions == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "max_sessions 必须 ≥ 1（0 会让所有接入都被判忙）",
            ));
        }
        if self.streams == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "streams 必须 ≥ 1（1 表示关闭多流）",
            ));
        }
        let dest = normalize(&self.destination);
        let allowed = self.allow.iter().any(|a| {
            let a = normalize(a);
            dest == a || dest.starts_with(&a)
        });
        if !allowed {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "destination {} is outside the allow list",
                    self.destination.display()
                ),
            ));
        }
        // v0.16：每个可选落点也必须在白名单内，id 不能为空或重复——
        // 这些是目前发送方唯一能指定的东西，配错了会造成「选得到但写不进」。
        let mut seen = std::collections::HashSet::new();
        for d in &self.destinations {
            let id = d.id.trim();
            if id.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("destinations 里有空 id（path {}）", d.path.display()),
                ));
            }
            if !seen.insert(id.to_string()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("destinations 里 id 重复：{id}"),
                ));
            }
            let p = normalize(&d.path);
            let ok = self.allow.iter().any(|a| {
                let a = normalize(a);
                p == a || p.starts_with(&a)
            });
            if !ok {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "destination {id} 的 path {} 不在 allow 内",
                        d.path.display()
                    ),
                ));
            }
        }
        Ok(())
    }
}

fn normalize(p: &Path) -> PathBuf {
    // 只做词法归一，不触碰文件系统；相对路径统一按当前目录展开
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(p)
    };
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub ts: i64,
    pub txn_id: String,
    pub files: u64,
    pub bytes: u64,
    pub verified: bool,
    pub detail: String,
    // 以下几项是 v0.5.3 新增（来源设备与落点）。
    // 旧 history.jsonl 的行没有这些键，所以逐个 #[serde(default)]：
    // 少了就按空值读，绝不能因为多了字段就把旧历史整行丢掉。
    #[serde(default)]
    pub peer_name: String,
    #[serde(default)]
    pub peer_id: String,
    #[serde(default)]
    pub peer_platform: String,
    #[serde(default)]
    pub peer_addr: String,
    /// 实际落点的根目录名（相对接收目录），不记录每个文件，避免历史行随文件数膨胀
    #[serde(default)]
    pub roots: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PeerInfo {
    pub addr: String,
    pub name: String,
    pub fingerprint: String,
    pub last_seen: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CurrentTransfer {
    pub txn_id: String,
    pub files: u64,
    pub bytes: u64,
    pub started_at: i64,
}

/// 管理页发起的一次发送任务。
/// 只保留最近一条：页面同一时间只允许一个发送任务，
/// 两个任务并行会把进度和「谁在发」搅在一起，而家用场景没有并发的必要。
#[derive(Debug, Clone, Serialize)]
pub struct SendJob {
    pub target: String,
    pub path: String,
    /// scanning（扫描/算哈希，没有总字节）| sending | done | failed
    pub phase: String,
    pub percent: u32,
    pub files: u64,
    pub bytes_sent: u64,
    pub total_bytes: u64,
    pub blocks_sent: u64,
    pub total_blocks: u64,
    pub current: String,
    pub speed_bps: u64,
    /// 接收端按「同路径同内容」跳过的文件数（v0.9 增量同步）
    pub files_skipped: u64,
    pub ok: bool,
    pub reason: Option<String>,
    pub started_at: i64,
    pub finished_at: Option<i64>,
}

impl SendJob {
    pub fn running(&self) -> bool {
        self.phase == "scanning" || self.phase == "sending"
    }
}

/// history 轮询只读尾部这么多字节。窗口是 2 天，正常使用下 2MiB 足够覆盖。
const HISTORY_TAIL_BYTES: u64 = 2 * 1024 * 1024;

/// 读文件尾部（最多 max 字节）。文件比 max 小就整份读。
/// 从中间截断时第一行可能是半行，直接丢掉——JSON 解析会失败，调用方本来也 filter_map 掉。
fn read_tail(path: &Path, max: u64) -> io::Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = fs::File::open(path)?;
    let len = f.metadata()?.len();
    let start = len.saturating_sub(max);
    if start > 0 {
        f.seek(SeekFrom::Start(start))?;
    }
    let mut buf = Vec::new();
    f.take(max).read_to_end(&mut buf)?;
    // 非 UTF-8 边界（截断在多字节字符中间）时用 lossy，坏行会被 JSON 解析过滤掉
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

pub struct DaemonState {
    pub config: Mutex<Config>,
    pub config_path: PathBuf,
    pub log_path: PathBuf,
    pub history_path: PathBuf,
    /// 管理页与 CLI 共用同一个文件路径，不各自维护副本，状态天然一致。
    /// Arc 是为了把同一个实例交给并发会话的信任门禁，避免门禁另开一份缓存。
    pub trust: Arc<TrustStore>,
    pub started_at: i64,
    pub current: Mutex<Option<CurrentTransfer>>,
    pub peers: Mutex<Vec<PeerInfo>>,
    pub log_lines: Mutex<Vec<(i64, String, String)>>,
    pub history: Mutex<Vec<HistoryEntry>>,
    /// 管理页的发送任务（最近一次）。页面按它渲染进度与失败原因。
    pub send_job: Mutex<Option<SendJob>>,
    /// v0.20：二维码一次性令牌。管理页生成/作废，接收端门禁消费，必须是同一个实例。
    pub pair: Arc<crate::pair::PairTokens>,
    /// 当前生效的日志级别（log_level_rank 的数值）。
    /// 用原子量而不是每次读 config 锁：log() 会在若干已持锁的路径里被调用，
    /// 再取 config 锁有自锁风险。
    log_level: AtomicU8,
    /// 日志文件大小上限，同样用原子量避免在 log() 里取 config 锁；0 = 不轮转
    log_max_bytes: AtomicU64,
    /// 日志/历史保留窗口（秒），由配置 log_days 换算。用原子量是为了 log() 与
    /// recent_logs() 不必去抢 config 锁（前者常在已持锁路径里调用）。
    log_window_secs: AtomicU64,
    /// 「刷新设备」结果的短缓存 (取到时刻毫秒, 设备列表)。
    /// 发现要等一个广播周期（5.5 秒），每个请求都真等会占满管理页的连接线程。
    pub discover_cache: Mutex<Option<(u128, Vec<PeerInfo>)>>,
    /// 「刷新设备」单飞标记：同一时刻只让一条请求真正等广播，其余轮询缓存。
    pub discover_busy: Mutex<bool>,
    /// 运行中的信任门禁。管理页把「严格配对模式」切回 closed 后必须立刻生效——
    /// 之前门禁的 mode 在启动时固化，页面显示已关闭、实际仍放行（fail-open）。
    pub gate: Mutex<Option<Arc<crate::session::TrustGate>>>,
    /// 配置落盘的串行化锁。以前是在持有 config 锁的状态下直接 save()，
    /// 磁盘慢/被占用时会把所有只读配置的请求（状态页、发送、信任）一起卡住。
    /// 现在改成：拿 config 锁只做内存修改并克隆一份，释放后再拿这把锁落盘，
    /// 既保证多次保存不交错写同一文件，又不让 IO 挡住读者。
    pub config_save: Mutex<()>,
}

impl DaemonState {
    pub fn new(config: Config, config_path: PathBuf) -> io::Result<Self> {
        config.validate()?;
        fs::create_dir_all(&config.destination)?;
        fs::create_dir_all(&config.log_dir)?;
        fs::create_dir_all(&config.queue_dir)?;
        let log_path = config.log_dir.join("daemon.log");
        let history_path = config.log_dir.join("history.jsonl");
        let trust = Arc::new(TrustStore::new(&config.identity_dir));
        // 配置里的级别在这里定一次；非法取值立刻写一条 warn 说明实际按 info 运行，
        // 与 trust_mode 的处理一致——悄悄回落会让人以为开关生效了。
        let configured = config.log_level.clone();
        let rank = log_level_rank(&configured);
        let max_bytes = config.log_max_bytes;
        let window = log_window_secs(config.log_days).max(0) as u64;
        let state = Self {
            config: Mutex::new(config),
            config_path,
            log_path,
            history_path,
            trust,
            started_at: now_secs(),
            current: Mutex::new(None),
            peers: Mutex::new(Vec::new()),
            log_lines: Mutex::new(Vec::new()),
            history: Mutex::new(Vec::new()),
            send_job: Mutex::new(None),
            pair: Arc::new(crate::pair::PairTokens::new()),
            gate: Mutex::new(None),
            discover_cache: Mutex::new(None),
            discover_busy: Mutex::new(false),
            log_level: AtomicU8::new(rank.unwrap_or(2)),
            log_max_bytes: AtomicU64::new(max_bytes),
            log_window_secs: AtomicU64::new(window),
            config_save: Mutex::new(()),
        };
        if rank.is_none() {
            state.log(
                "warn",
                &format!("log_level={configured} 非法，已按 info 记录（可选 error / warn / info / debug）"),
            );
        }
        Ok(state)
    }

    /// 切换级别，供环境变量覆盖与后续运行期调整使用。
    /// 非法取值不改动当前级别并返回 false，由调用方决定怎么提示。
    pub fn set_log_level(&self, level: &str) -> bool {
        match log_level_rank(level) {
            Some(rank) => {
                self.log_level.store(rank, Ordering::Relaxed);
                true
            }
            None => false,
        }
    }

    pub fn log_level(&self) -> &'static str {
        log_level_name(self.log_level.load(Ordering::Relaxed))
    }

    pub fn log(&self, level: &str, msg: &str) {
        // 用户可控内容（目标地址、路径、指纹）会拼进日志。若带 \r\n\t 会注入伪造日志行、
        // 打乱按行/按 tab 的解析，审计失真。这里统一把控制字符换成空格（单一收口点）。
        let msg: String = msg
            .chars()
            .map(|c| {
                if c == '\t' || c == '\r' || c == '\n' || (c as u32) < 0x20 {
                    ' '
                } else {
                    c
                }
            })
            .collect();
        // 再按长度截断：txnId/version/设备名都来自对端，64 KiB 的首包全塞进 msg 时
        // 每条拒绝日志都会带 64 KiB 进内存表与磁盘，几万次连接就能把 daemon 撑爆。
        const MAX_LOG_MSG: usize = 4096;
        let msg: String = if msg.chars().count() > MAX_LOG_MSG {
            let mut t: String = msg.chars().take(MAX_LOG_MSG).collect();
            t.push_str("…(截断)");
            t
        } else {
            msg
        };
        let msg = msg.as_str();
        // 低于当前级别的行直接丢：内存与磁盘都不留，免得「调试关了日志还在涨」
        let rank = log_level_rank(level).unwrap_or(2);
        if rank > self.log_level.load(Ordering::Relaxed) {
            return;
        }
        let ts = now_secs();
        {
            let mut lines = self.log_lines.lock().unwrap_or_else(|e| e.into_inner());
            lines.push((ts, level.into(), msg.into()));
            // 内存里只保留窗口内的行，磁盘上的旧行不删
            let cutoff = ts - self.window_secs() as i64;
            lines.retain(|(t, _, _)| *t >= cutoff);
        }
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log_path)
        {
            // 一次 write_all 落整行：writeln! 拆两次 write，和 CLI 同时写会插坏行
            let _ = f.write_all(format!("{ts}\t{level}\t{msg}\n").as_bytes());
        }
        // 写完再判断大小：轮转点落在整行之后，归档文件不会切出半行
        self.rotate_if_needed();
    }

    /// 超过大小上限就把 daemon.log 改名成 daemon_<YYYYMMDD-HHmm>.log，再新建一份继续写。
    /// 只改名不删除（规范 #21）；同一分钟内重复触发时文件名追加序号，不覆盖既有归档。
    /// 当前生效的日志/历史保留窗口（秒）。
    fn window_secs(&self) -> u64 {
        self.log_window_secs.load(Ordering::Relaxed)
    }

    fn rotate_if_needed(&self) {
        let limit = self.log_max_bytes.load(Ordering::Relaxed);
        if limit == 0 {
            return;
        }
        let size = fs::metadata(&self.log_path).map(|m| m.len()).unwrap_or(0);
        if size <= limit {
            return;
        }
        let stamp = local_stamp();
        let mut target = self.log_path.with_file_name(format!("daemon_{stamp}.log"));
        let mut n = 2;
        while target.exists() {
            target = self
                .log_path
                .with_file_name(format!("daemon_{stamp}-{n}.log"));
            n += 1;
        }
        // 改名失败（占用/权限）就不硬来：宁可继续写大文件，也不能把日志写丢
        if fs::rename(&self.log_path, &target).is_err() {
            return;
        }
        // 新文件开头留一行去向说明，免得看日志时误以为中间断档
        if let Some(name) = target.file_name().and_then(|n| n.to_str()) {
            if let Ok(mut f) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.log_path)
            {
                let _ = writeln!(
                    f,
                    "{}\tinfo\t日志轮转：上一份归档为 {name}（上限 {limit} 字节）",
                    now_secs()
                );
            }
        }
    }

    pub fn recent_logs(&self) -> Vec<(i64, String, String)> {
        let cutoff = now_secs() - self.window_secs() as i64;
        // 优先读磁盘，这样进程重启后日志仍在（2 天窗口）
        let mut out = Vec::new();
        if let Ok(text) = fs::read_to_string(&self.log_path) {
            for line in text.lines() {
                let mut it = line.splitn(3, '\t');
                let ts = it.next().and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
                if ts < cutoff {
                    continue;
                }
                let level = it.next().unwrap_or("info").to_string();
                let msg = it.next().unwrap_or("").to_string();
                out.push((ts, level, msg));
            }
        }
        out
    }

    pub fn add_history(&self, entry: HistoryEntry) {
        self.history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(entry.clone());
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.history_path)
        {
            if let Ok(line) = serde_json::to_string(&entry) {
                // 一次 write_all 落整行：writeln! 是「正文+换行」两次 write，
                // 多会话并发追加时行会互相插断，产生读端直接跳过的坏 JSON（历史丢失）。
                let mut buf = line.into_bytes();
                buf.push(b'\n');
                let _ = f.write_all(&buf);
            }
        }
    }

    pub fn recent_history(&self) -> Vec<HistoryEntry> {
        let cutoff = now_secs() - self.window_secs() as i64;
        // 只读文件尾部：history.jsonl 是只增的，管理页每 10 秒轮询一次，
        // 每次都全量 read_to_string 会随使用年限线性变慢（一年后每次轮询读几十 MB，
        // 再丢掉绝大部分）。窗口只关心最近 2 天，读尾部 2MiB 足够覆盖。
        if let Ok(text) = read_tail(&self.history_path, HISTORY_TAIL_BYTES) {
            return text
                .lines()
                .filter_map(|l| serde_json::from_str::<HistoryEntry>(l).ok())
                .filter(|e| e.ts >= cutoff)
                .collect();
        }
        self.history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|e| e.ts >= cutoff)
            .cloned()
            .collect()
    }

    pub fn upsert_peer(&self, peer: PeerInfo) {
        let mut peers = self.peers.lock().unwrap_or_else(|e| e.into_inner());
        // v0.13.5：同一指纹视为同一台设备。多网卡或开 VPN 时同一设备会从不同地址出现，
        // 只按地址去重会在列表里堆出好几条同名设备；这里连它的旧地址一起替换。
        peers.retain(|p| p.fingerprint != peer.fingerprint && p.addr != peer.addr);
        peers.push(peer);
        // 未鉴权 UDP 公告可无限刷：设硬上限并淘汰最旧的，避免内存被撑爆
        const MAX_PEERS: usize = 256;
        if peers.len() > MAX_PEERS {
            peers.sort_by_key(|p| p.last_seen);
            let drop_n = peers.len() - MAX_PEERS;
            peers.drain(0..drop_n);
        }
    }

    /// 管理页要显示的设备列表（v0.13.5）：
    /// - 过滤回环地址：那是同机自动化验证发的公告，不是用户设备；
    /// - 过滤 2 分钟没再出现的条目：设备关机或换网段后不该一直挂在列表里。
    pub fn visible_peers(&self) -> Vec<PeerInfo> {
        let cutoff = crate::queue::now_secs() - 120;
        self.peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|p| {
                p.last_seen >= cutoff
                    && !p.addr.starts_with("127.0.0.1:")
                    && !p.addr.starts_with("localhost:")
            })
            .cloned()
            .collect()
    }
}

/// 崩溃现场留痕（AGENTS #13：时间 + 退出码 + 最后 20 行日志）。
/// 直接读磁盘尾部而不查内存缓冲：panic 可能正好发生在持有 log_lines 锁的路径上，
/// 再去取锁会二次 panic，现场就什么都留不下了。
pub fn install_panic_hook(state: Arc<DaemonState>) {
    std::panic::set_hook(Box::new(move |info| {
        let payload = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "（非文本 panic 内容）".into());
        let at = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_else(|| "-".into());
        // 注意：被 catch_unwind 捕获的线程 panic 进程并不会退出（更不会是 101），
        // 所以这里只记「panic 现场」，不再断言退出码，避免误导排障。
        let record = format!(
            "{}\terror\tpanic 记录（未捕获时 Rust 默认退出码 101）位置={at} 原因={payload}\n--- 最后 20 行日志 ---\n{}--- 日志末尾 ---\n",
            now_secs(),
            tail_lines(&state.log_path, 20)
        );
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&state.log_path)
        {
            let _ = f.write_all(record.as_bytes());
        }
        // 同时打到 stderr：前台运行时不用翻文件就能看到
        eprint!("{record}");
    }));
}

/// 归档文件名里的本地时间戳（YYYYMMDD-HHmm），按规范 5.4 的命名模式。
/// 取不到本机时区（个别精简环境）退回 UTC：差几小时也比日志写不下去、轮转不了强。
fn local_stamp() -> String {
    let now = time::OffsetDateTime::now_local().unwrap_or_else(|_| time::OffsetDateTime::now_utc());
    format!(
        "{:04}{:02}{:02}-{:02}{:02}",
        now.year(),
        now.month() as u8,
        now.day(),
        now.hour(),
        now.minute()
    )
}

/// 取文件末尾 n 行；读失败返回空串——崩溃留痕自身绝不能再 panic。
fn tail_lines(path: &Path, n: usize) -> String {
    let text = fs::read_to_string(path).unwrap_or_default();
    let all: Vec<&str> = text.lines().collect();
    let mut out = all[all.len().saturating_sub(n)..].join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// log_days 以前是死配置（窗口硬编码 2 天）。这条守住它真的接线了：
    /// 设 7 天就该按 7 天过滤，设 0 退回默认而不是「把日志全滤掉」。
    #[test]
    fn log_days_actually_controls_the_window() {
        assert_eq!(log_window_secs(2), 2 * 24 * 3600);
        assert_eq!(log_window_secs(7), 7 * 24 * 3600);
        assert_eq!(
            log_window_secs(0),
            LOG_WINDOW_SECS,
            "0 应退回默认，不能变成窗口 0"
        );
        assert_eq!(log_window_secs(-5), LOG_WINDOW_SECS, "负数同理");
    }

    /// v1.6.3：history 轮询改成只读尾部。守住三点：小文件整份读、大文件只读尾部、
    /// 从中间截断产生的半行/半个多字节字符不能让函数报错（坏行由调用方 JSON 解析过滤）。
    #[test]
    fn read_tail_reads_only_the_end_and_tolerates_a_cut_character() {
        let dir = std::env::temp_dir().join(format!("tc-tail-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("h.jsonl");

        // 小文件：整份返回
        fs::write(&p, "aaa\nbbb\n").unwrap();
        assert_eq!(read_tail(&p, 1024).unwrap(), "aaa\nbbb\n");

        // 大文件：只返回尾部 max 字节，且必须是结尾那段
        let body = "x".repeat(1000) + "\nTAILMARK\n";
        fs::write(&p, &body).unwrap();
        let got = read_tail(&p, 20).unwrap();
        assert!(got.ends_with("TAILMARK\n"), "应只读尾部，实际拿到 {got:?}");
        assert!(got.len() <= 20);

        // 截断点落在多字节字符中间：不能 panic/报错，用 lossy 兜住
        fs::write(&p, "开头".repeat(50)).unwrap(); // 每字 3 字节，共 300 字节
        let got = read_tail(&p, 100).unwrap(); // 100 不是 3 的倍数，必然切在字中间
        assert!(!got.is_empty(), "截在多字节字符中间也要能返回内容");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn destination_outside_allow_list_is_rejected() {
        let c = Config {
            destination: PathBuf::from("D:/elsewhere"),
            allow: vec![PathBuf::from("D:/allowed")],
            ..Config::default()
        };
        assert!(c.validate().is_err());
    }

    /// max_sessions / streams 写成 0 属于明显误配：启动即报错，别让它带着跑。
    #[test]
    fn zero_max_sessions_or_streams_is_rejected() {
        let c = Config::default();
        assert!(c.validate().is_ok(), "默认配置应通过校验");

        // 用结构体更新而不是逐字段赋值（clippy::field_reassign_with_default）
        let c0 = Config {
            max_sessions: 0,
            ..c.clone()
        };
        assert_eq!(
            c0.validate().unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        let c = Config {
            streams: 0,
            ..Config::default()
        };
        assert_eq!(
            c.validate().unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn config_roundtrip() {
        let dir = std::env::temp_dir().join(format!("tc-config-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.toml");
        let c = Config::default();
        c.save(&p).unwrap();
        let back = Config::load_or_create(&p).unwrap();
        assert_eq!(back.listen, c.listen);
        assert_eq!(back.log_days, 2);
        assert_eq!(back.log_level, "info");
    }

    /// 调试开关的「关」：默认 info 下 debug 行既不进内存也不进磁盘。
    #[test]
    fn debug_lines_are_dropped_at_info_level() {
        let st = test_state("tc-loglevel-off");
        assert_eq!(st.log_level(), "info");
        st.log("debug", "这条不该出现");
        st.log("info", "这条要出现");
        let text = fs::read_to_string(&st.log_path).unwrap();
        assert!(!text.contains("这条不该出现"));
        assert!(text.contains("这条要出现"));
        assert!(st
            .recent_logs()
            .iter()
            .all(|(_, _, m)| !m.contains("这条不该出现")));
    }

    /// 调试开关的「开」：切到 debug 后 debug 行照常落盘。
    #[test]
    fn debug_lines_are_written_after_switching_to_debug() {
        let st = test_state("tc-loglevel-on");
        assert!(st.set_log_level("debug"));
        st.log("debug", "这条要出现");
        let text = fs::read_to_string(&st.log_path).unwrap();
        assert!(text.contains("这条要出现"));
    }

    /// 级别写错时按 info 运行，并留一条 warn 说明，避免误以为 debug 已生效。
    #[test]
    fn invalid_log_level_falls_back_to_info_with_warning() {
        let st = test_state_with_level("tc-loglevel-bad", "trace");
        let text = fs::read_to_string(&st.log_path).unwrap();
        assert!(text.contains("log_level=trace 非法"));
        assert_eq!(st.log_level(), "info");
        st.log("info", "信息仍记录");
        assert!(fs::read_to_string(&st.log_path)
            .unwrap()
            .contains("信息仍记录"));
    }

    /// 崩溃留痕：能拿到最后 N 行；文件不存在时也不能 panic。
    #[test]
    fn tail_lines_reads_last_lines_and_tolerates_missing_file() {
        let dir = std::env::temp_dir().join("tc-taillines");
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("x.log");
        let body: String = (1..=30).map(|i| format!("第{i}行\n")).collect();
        fs::write(&p, body).unwrap();
        let tail = tail_lines(&p, 20);
        assert!(tail.starts_with("第11行"));
        assert!(tail.ends_with("第30行\n"));
        assert_eq!(tail.lines().count(), 20);
        assert_eq!(tail_lines(&dir.join("missing.log"), 20), "");
    }

    /// panic 钩子要真的把「时间 + 退出码 + 最后 20 行」写进日志。
    /// 用 catch_unwind 拦住 panic，测完恢复原钩子，避免影响同进程里的其他用例输出。
    #[test]
    fn panic_hook_writes_crash_record_with_tail() {
        let st = Arc::new(test_state("tc-panic-hook"));
        st.log("info", "崩溃前的最后一条");
        let prev = std::panic::take_hook();
        install_panic_hook(Arc::clone(&st));
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| panic!("验证崩溃留痕")));
        std::panic::set_hook(prev);
        assert!(r.is_err());

        let text = fs::read_to_string(&st.log_path).unwrap();
        assert!(text.contains("panic 记录（未捕获时 Rust 默认退出码 101）"));
        assert!(text.contains("验证崩溃留痕"));
        assert!(text.contains("崩溃前的最后一条"));
    }

    /// 按大小轮转：越过上限后 daemon.log 改名成带日期戳的归档，新文件从小体积重新开始；
    /// 归档文件保留不删，且新文件首行写明去向，便于顺藤摸瓜。
    #[test]
    fn log_rotates_when_size_limit_exceeded() {
        let st = test_state_with("tc-rotate", "info", 512);
        for i in 0..40 {
            st.log(
                "info",
                &format!("轮转测试第 {i} 行：为尽快越过 512 字节上限，这行写长一点"),
            );
        }
        let dir = st.log_path.parent().unwrap();
        let names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with("daemon_"))
            .collect();
        assert!(!names.is_empty(), "越过上限后应出现归档文件");
        assert!(
            names.iter().all(|n| n.ends_with(".log")),
            "归档应为 .log：{names:?}"
        );
        // 归档名形如 daemon_20261113-1953.log
        let core = names[0]
            .trim_start_matches("daemon_")
            .trim_end_matches(".log");
        assert!(
            core.chars().take(8).all(|c| c.is_ascii_digit()),
            "日期段应为 8 位数字：{core}"
        );
        assert_eq!(core.chars().nth(8), Some('-'));

        let current = fs::metadata(&st.log_path).unwrap().len();
        assert!(
            current <= 1024,
            "轮转后当前文件应远小于上限，实际 {current} 字节"
        );
        assert!(
            fs::read_to_string(&st.log_path)
                .unwrap()
                .contains("日志轮转：上一份归档为"),
            "新文件首行应说明归档去向"
        );
    }

    /// 上限为 0 表示不轮转：一直写在同一个文件里。
    #[test]
    fn zero_limit_disables_rotation() {
        let st = test_state_with("tc-rotate-off", "info", 0);
        for i in 0..80 {
            st.log("info", &format!("不轮转第 {i} 行"));
        }
        let names: Vec<String> = fs::read_dir(st.log_path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with("daemon_"))
            .collect();
        assert!(names.is_empty(), "关闭轮转时不应产生归档：{names:?}");
        assert!(fs::metadata(&st.log_path).unwrap().len() > 512);
    }

    fn test_state(name: &str) -> DaemonState {
        test_state_with_level(name, "info")
    }

    fn test_state_with_level(name: &str, level: &str) -> DaemonState {
        // 轮转上限取默认值，避免日志测试意外触发轮转
        test_state_with(name, level, Config::default().log_max_bytes)
    }

    fn test_state_with(name: &str, level: &str, max_bytes: u64) -> DaemonState {
        let dir = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut cfg = Config::default();
        cfg.destination = dir.join("received");
        cfg.identity_dir = dir.join("identity");
        cfg.log_dir = dir.join("logs");
        cfg.queue_dir = dir.join("queue");
        cfg.allow = vec![dir.join("received")];
        cfg.log_level = level.into();
        cfg.log_max_bytes = max_bytes;
        DaemonState::new(cfg, dir.join("config.toml")).unwrap()
    }

    #[test]
    fn only_two_days_of_logs_are_returned_and_nothing_is_deleted() {
        let dir = std::env::temp_dir().join(format!("tc-log-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut cfg = Config::default();
        cfg.destination = dir.join("received");
        cfg.identity_dir = dir.join("identity");
        cfg.log_dir = dir.join("logs");
        cfg.queue_dir = dir.join("queue");
        cfg.allow = vec![dir.join("received")];
        let st = DaemonState::new(cfg, dir.join("config.toml")).unwrap();

        let old = now_secs() - 3 * 24 * 3600;
        fs::write(&st.log_path, format!("{old}\tinfo\t旧日志\n")).unwrap();
        st.log("info", "新日志");

        let logs = st.recent_logs();
        assert_eq!(logs.len(), 1);
        assert!(logs[0].2.contains("新日志"));
        // 过期行只是不展示，文件必须还在
        assert!(st.log_path.exists());
        assert!(fs::read_to_string(&st.log_path).unwrap().contains("旧日志"));
    }

    /// 升级前写下的历史行没有来源与落点字段，读历史时不能因此整行丢失。
    #[test]
    fn history_lines_written_before_v053_still_load() {
        let dir = std::env::temp_dir().join(format!("tc-hist-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut cfg = Config::default();
        cfg.destination = dir.join("received");
        cfg.identity_dir = dir.join("identity");
        cfg.log_dir = dir.join("logs");
        cfg.queue_dir = dir.join("queue");
        cfg.allow = vec![dir.join("received")];
        let st = DaemonState::new(cfg, dir.join("config.toml")).unwrap();

        // 时间用当前值，否则会被 2 天窗口过滤掉，测不到「解析」这一步
        let ts = now_secs();
        let legacy = format!(
            r#"{{"ts":{ts},"txn_id":"old-1","files":3,"bytes":900,"verified":true,"detail":"完成"}}"#
        );
        let with_peer = format!(
            r#"{{"ts":{ts},"txn_id":"new-1","files":1,"bytes":10,"verified":true,"detail":"完成","peer_name":"客厅笔记本","peer_id":"dev-9","peer_platform":"android","peer_addr":"203.0.113.7:50001","roots":["照片"]}}"#
        );
        fs::write(&st.history_path, format!("{legacy}\n{with_peer}\n")).unwrap();

        let hist = st.recent_history();
        assert_eq!(hist.len(), 2, "旧行与新行都应可读");
        assert_eq!(hist[0].txn_id, "old-1");
        assert!(hist[0].peer_name.is_empty() && hist[0].roots.is_empty());
        assert_eq!(hist[1].peer_name, "客厅笔记本");
        assert_eq!(hist[1].roots, vec!["照片".to_string()]);
    }

    /// 无 trust_mode 的配置（旧配置/新装）：安全默认为 closed（需配对/批准），不解析失败也不空串。
    /// 缺省给 open 等于让同网段任何人免鉴权写盘，上架审核明确不接受。
    #[test]
    fn legacy_config_without_trust_mode_defaults_to_closed() {
        let dir = std::env::temp_dir().join(format!("tc-trustcfg-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.toml");
        fs::write(
            &p,
            "listen = \"127.0.0.1:1\"\nmanage = \"127.0.0.1:2\"\ndestination = \"received\"\nallow = [\"received\"]\n",
        )
        .unwrap();
        let c = Config::load_or_create(&p).unwrap();
        assert_eq!(c.trust_mode, "closed");
    }
}
