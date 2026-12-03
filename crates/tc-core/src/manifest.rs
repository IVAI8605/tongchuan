use crate::frame::BLOCK_SIZE;
use crate::hash::{hash_bytes, hash_file};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub platform: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Root {
    pub id: String,
    pub name: String,
    /// 发送端意图；接收端在 MANIFEST_ACK 里用 accept/skip 回应，目录级选择性接收靠这一对字段。
    pub mode: String,
    /// 显式列出所有目录（含空目录），空串表示根本身。LocalSend 只枚举文件，空目录必丢。
    pub dirs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEntry {
    pub id: String,
    #[serde(rename = "rootId")]
    pub root_id: String,
    #[serde(rename = "relPath")]
    pub rel_path: String,
    pub size: u64,
    pub mtime: i64,
    pub mode: u32,
    pub blake3: String,
    #[serde(rename = "blockHashes")]
    pub block_hashes: Vec<String>,
}

impl FileEntry {
    pub fn block_count(&self) -> u32 {
        self.size.div_ceil(BLOCK_SIZE as u64) as u32
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    #[serde(rename = "txnId")]
    pub txn_id: String,
    pub device: DeviceInfo,
    pub roots: Vec<Root>,
    pub files: Vec<FileEntry>,
    #[serde(rename = "totalBytes")]
    pub total_bytes: u64,
    #[serde(rename = "totalFiles")]
    pub total_files: u64,
}

impl Manifest {
    /// 上界校验：发送方（尤其 open 模式下任意受信/陌生设备）可以在清单里声明任意 size，
    /// 若不封顶，`block_count()` 会算出几十亿块，接收端据此分配请求表/位图直接 OOM。
    /// 这里在任何落盘/分配之前把明显不合理的清单拒掉。
    pub fn validate_bounds(&self) -> Result<(), String> {
        const MAX_FILES: usize = 5_000_000;
        const MAX_TOTAL_BYTES: u64 = 8 * 1024 * 1024 * 1024 * 1024; // 8 TiB
                                                                    // 单文件块数：8 TiB / 8 MiB = 1,048,576 块就是绝对上限，再多也超出总字节上限。
                                                                    // 旧值 16M 块（≈128 PiB）纯属摆设，会被用来放大内存分配，收紧到实际可达范围。
        const MAX_BLOCKS_PER_FILE: u64 = 1_100_000;
        // 目录维度同样要设上限：roots/dirs 之前完全不查，64 MiB 清单能塞进上百万条目录，
        // 接收端 plan_layout 会为每条目录做一次 canonicalize，CPU/内存被放大到不可用。
        const MAX_ROOTS: usize = 4096;
        const MAX_TOTAL_DIRS: usize = 200_000;
        const MAX_DIR_CHARS: usize = 32 * 1024 * 1024;
        if self.files.len() > MAX_FILES {
            return Err(format!("清单文件数过多（{}）", self.files.len()));
        }
        if self.roots.len() > MAX_ROOTS {
            return Err(format!("清单根目录数过多（{}）", self.roots.len()));
        }
        let mut total_dirs = 0usize;
        let mut dir_chars = 0usize;
        for r in &self.roots {
            total_dirs += r.dirs.len();
            dir_chars += r.dirs.iter().map(|d| d.len()).sum::<usize>();
        }
        if total_dirs > MAX_TOTAL_DIRS {
            return Err(format!("清单目录数过多（{total_dirs}）"));
        }
        if dir_chars > MAX_DIR_CHARS {
            return Err(format!("清单目录名总长度过大（{dir_chars} 字节）"));
        }
        // 关键：以「各文件 size 之和」为准，而不是只信声明里的 total_bytes。
        // 攻击方式：total_bytes 填 0 绕过字节上限，但 files 里塞超大 size，接收端照样按 size
        // 展开块、分配请求表。所以这里累加真实 size 并据此判断，同时要求 total_bytes 与之一致。
        let mut sum_bytes: u128 = 0;
        let mut sum_blocks: u128 = 0;
        for f in &self.files {
            let bc = f.size.div_ceil(BLOCK_SIZE as u64);
            if bc > MAX_BLOCKS_PER_FILE {
                return Err(format!("单文件块数过大（{} 块）", bc));
            }
            sum_bytes += f.size as u128;
            sum_blocks += bc as u128;
        }
        if sum_bytes > MAX_TOTAL_BYTES as u128 {
            return Err(format!("各文件 size 之和过大（{sum_bytes}）"));
        }
        if sum_bytes != self.total_bytes as u128 {
            return Err(format!(
                "清单 totalBytes（{}）与各文件 size 之和（{sum_bytes}）不一致",
                self.total_bytes
            ));
        }
        // 总块数上限：请求表每条 (file, block) 占 16 字节，6M 条 ≈ 96 MiB，够大又不会撑爆内存。
        const MAX_TOTAL_BLOCKS: u128 = 6_000_000;
        if sum_blocks > MAX_TOTAL_BLOCKS {
            return Err(format!("清单总块数过大（{sum_blocks}）"));
        }
        Ok(())
    }
}

/// 扫描若干根目录，一次算出清单与所有哈希。
/// read_dir 不保证顺序，这里显式排序，否则发送端算出的 fileId 序号在两端可能对不上。
///
/// 入参既可以是目录，也可以是单个文件：
/// - 目录：以目录名为根，整棵子树一起发（原有行为）
/// - 文件：按父目录分组，以父目录名为根、文件名作为相对路径。
///   这样「从相册选 3 张图」会落到 `dest/Camera/xxx.jpg`，而不是把整个 Camera 目录都发过去。
pub fn build_manifest(paths: &[PathBuf], device: DeviceInfo) -> io::Result<Manifest> {
    build_manifest_with_progress(paths, device, None)
}

/// 带扫描进度的清单构建。回调参数是 (已处理文件数, 已处理字节数)：
/// 大目录要逐个文件算 BLAKE3，没有这个回调时界面在几分钟内完全看不到变化。
///
/// 分两遍走：第一遍只枚举目录、取元数据（顺序决定 fileId，必须稳定且很便宜），
/// 第二遍才把真正耗时的 BLAKE3 并行化。实测 6.9 GB 单线程要 21.5 秒，
/// 是「点下发送到第一块数据出网」这段空窗的主要来源。
pub fn build_manifest_with_progress(
    paths: &[PathBuf],
    device: DeviceInfo,
    mut on_file: Option<&mut dyn FnMut(u64, u64)>,
) -> io::Result<Manifest> {
    let mut roots = Vec::new();
    let mut jobs: Vec<HashJob> = Vec::new();
    let mut total_bytes = 0u64;

    let specs = plan_roots(paths)?;
    for (i, (name, root_path, preset)) in specs.iter().enumerate() {
        let root_id = format!("r{i}");
        let mut dirs = vec![String::new()];
        let mut raw_files: Vec<(String, PathBuf)> = preset.clone();
        // 目录根才需要递归；文件根的文件清单已经在 plan_roots 里备好
        if raw_files.is_empty() {
            let mut skipped_links = 0usize;
            collect(
                root_path,
                Path::new(""),
                0,
                &mut dirs,
                &mut raw_files,
                &mut skipped_links,
            )?;
            if skipped_links > 0 {
                // 汇总一行：让用户知道少发了多少个链接目标（而不是静默少一整棵子树）
                eprintln!(
                    "WARN: 跳过 {skipped_links} 个目录联接/符号链接（不跟随，避免越界或成环）"
                );
            }
        }
        dirs.sort();
        raw_files.sort_by(|a, b| a.0.cmp(&b.0));

        for (rel, abs) in raw_files {
            let meta = fs::metadata(&abs)?;
            let size = meta.len();
            let mtime = meta
                .modified()?
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;
            total_bytes += size;
            jobs.push(HashJob {
                id: format!("f{}", jobs.len()),
                root_id: root_id.clone(),
                rel_path: rel,
                abs,
                size,
                mtime,
                mode: file_mode(&meta),
            });
        }

        roots.push(Root {
            id: root_id,
            name: name.clone(),
            mode: "send".into(),
            dirs,
        });
    }

    let total_files = jobs.len() as u64;
    let hashed = hash_jobs(&jobs, &mut on_file)?;
    let files: Vec<FileEntry> = jobs
        .into_iter()
        .zip(hashed)
        .map(|(j, (blake3, block_hashes))| FileEntry {
            id: j.id,
            root_id: j.root_id,
            rel_path: j.rel_path,
            size: j.size,
            mtime: j.mtime,
            mode: j.mode,
            blake3,
            block_hashes,
        })
        .collect();

    Ok(Manifest {
        txn_id: new_txn_id(),
        device,
        roots,
        total_files,
        total_bytes,
        files,
    })
}

/// 待哈希的一个文件。把元数据和路径先定下来，
/// 后面多线程只负责「读文件、算哈希」，不去碰任何共享的可变状态。
struct HashJob {
    id: String,
    root_id: String,
    rel_path: String,
    abs: PathBuf,
    size: u64,
    mtime: i64,
    mode: u32,
}

/// 并行算所有文件的 BLAKE3。线程数按 CPU 核数取但上限 7：
/// 手机 8 核（1 超大 + 3 大 + 4 小），留一颗小核给系统中断、FUSE 转发和 Wi-Fi 收发。
/// 冷缓存实测：7 线程 4.02 s、8 线程 4.04 s——第 8 根线程没有收益，
/// 所以停在上限 7，把最后一颗小核留给系统和 FUSE（详见规划文档 §12.8）。
fn hash_jobs(
    jobs: &[HashJob],
    on_file: &mut Option<&mut dyn FnMut(u64, u64)>,
) -> io::Result<Vec<(String, Vec<String>)>> {
    if jobs.is_empty() {
        return Ok(Vec::new());
    }
    let total = jobs.len();
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let workers = cores.clamp(1, 7).min(total);

    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let done_bytes = AtomicU64::new(0);
    let error: Mutex<Option<io::Error>> = Mutex::new(None);
    let out: Mutex<Vec<Option<(String, Vec<String>)>>> = Mutex::new(vec![None; total]);

    std::thread::scope(|s| {
        for idx in 0..workers {
            // 命名线程：排查时用 `top -H` 能直接分辨哈希线程，而不是一堆 unnamed。
            // 优先级不在这里调——前台 App 的线程 nice 已经是 -10（系统给的），
            // 再往下降需要 CAP_SYS_NICE，普通应用拿不到。
            // 显式取引用再 move 进闭包：直接 move 会把原子计数器本身移走，后续线程就用不了了。
            let (next, done, done_bytes, error, out) = (&next, &done, &done_bytes, &error, &out);
            let builder = std::thread::Builder::new().name(format!("tc-hash-{idx}"));
            // 线程起不来（极端资源不足）或 worker panic 都不能让主循环无限等：
            // 起不来直接置 error，worker 内 panic 用 catch_unwind 兜底置 error，主循环据此退出并回报，
            // 而不是 done 永远差 1、error 一直 None → 发送卡在「扫描中」不动。
            let spawned = builder.spawn_scoped(s, move || {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= total {
                            break;
                        }
                        // 任意一个文件失败就够了，其余线程尽快退出，不再白读盘
                        if error.lock().map(|g| g.is_some()).unwrap_or(true) {
                            break;
                        }
                        match hash_file(&jobs[i].abs) {
                            Ok(v) => {
                                if let Ok(mut g) = out.lock() {
                                    g[i] = Some(v);
                                }
                                done.fetch_add(1, Ordering::Relaxed);
                                done_bytes.fetch_add(jobs[i].size, Ordering::Relaxed);
                            }
                            Err(e) => {
                                if let Ok(mut g) = error.lock() {
                                    if g.is_none() {
                                        *g = Some(e);
                                    }
                                }
                                break;
                            }
                        }
                    }
                }))
                .map_err(|_| {
                    if let Ok(mut g) = error.lock() {
                        if g.is_none() {
                            *g = Some(io::Error::other("哈希线程异常退出"));
                        }
                    }
                });
            });
            if spawned.is_err() {
                if let Ok(mut g) = error.lock() {
                    if g.is_none() {
                        *g = Some(io::Error::other("哈希线程创建失败"));
                    }
                }
            }
        }
        // 进度回调只能在主线程调用：FnMut 不是 Sync，不能跨线程共享；
        // 这里轮流看一眼原子计数，间隔 150ms，界面上足够跟手又不浪费 CPU。
        // 另加 300s 无进展兜底：任何 worker 静默死掉都能跳出，不再永久阻塞发送。
        let mut last_done = 0usize;
        let mut last_bytes = 0u64;
        let mut last_progress = Instant::now();
        loop {
            let d = done.load(Ordering::Relaxed);
            let b = done_bytes.load(Ordering::Relaxed);
            if let Some(cb) = on_file.as_mut() {
                cb(d as u64, b);
            }
            if d >= total || error.lock().map(|g| g.is_some()).unwrap_or(true) {
                break;
            }
            if d != last_done || b != last_bytes {
                last_done = d;
                last_bytes = b;
                last_progress = Instant::now();
            } else if last_progress.elapsed() > Duration::from_secs(300) {
                if let Ok(mut g) = error.lock() {
                    if g.is_none() {
                        *g = Some(io::Error::other("哈希阶段长时间无进展，判定卡死"));
                    }
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(150));
        }
    });

    if let Some(e) = error.into_inner().unwrap_or(None) {
        return Err(e);
    }
    out.into_inner()
        .unwrap_or_default()
        .into_iter()
        .map(|v| v.ok_or_else(|| io::Error::other("hash job missing")))
        .collect()
}

/// 统一的根规划：目录 → 自身；文件 → 按父目录归组。
/// 返回 (根名, 根基准目录, 预置文件清单)。
/// build_manifest 与发送端的源路径映射都依赖这一份规则，避免两边各算一套导致 fileId 对不上。
pub fn plan_roots(paths: &[PathBuf]) -> io::Result<Vec<(String, PathBuf, Vec<(String, PathBuf)>)>> {
    let mut specs: Vec<(String, PathBuf, Vec<(String, PathBuf)>)> = Vec::new();
    let mut file_groups: Vec<(PathBuf, Vec<PathBuf>)> = Vec::new();
    for p in paths {
        if p.is_dir() {
            let name = p
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad root name"))?
                .to_string();
            specs.push((name, p.clone(), Vec::new()));
        } else if p.is_file() {
            let parent = p.parent().unwrap_or_else(|| Path::new(".")).to_path_buf();
            match file_groups.iter_mut().find(|(d, _)| *d == parent) {
                Some((_, list)) => list.push(p.clone()),
                None => file_groups.push((parent, vec![p.clone()])),
            }
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("不是文件也不是目录: {}", p.display()),
            ));
        }
    }
    for (parent, list) in file_groups {
        let name = parent
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("共享")
            .to_string();
        let mut items = Vec::new();
        for f in list {
            let fname = f
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad file name"))?
                .to_string();
            items.push((fname, f));
        }
        specs.push((name, parent, items));
    }
    Ok(specs)
}

fn collect(
    root: &Path,
    rel: &Path,
    depth: usize,
    dirs: &mut Vec<String>,
    out: &mut Vec<(String, PathBuf)>,
    skipped_links: &mut usize,
) -> io::Result<()> {
    if depth > 64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "目录层级过深（>64），疑似目录联接成环: {}",
                root.join(rel).display()
            ),
        ));
    }
    for entry in fs::read_dir(root.join(rel))? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name
            .to_str()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "non-utf8 file name"))?
            .to_string();
        let child_rel = rel.join(&name);
        // 只有 Windows 需要把 `\` 归一成 `/`；Unix 上反斜杠是合法文件名字符，
        // 一并替换会让发送端按改写后的路径去开源文件，直接 NotFound（含该文件的整场传输都失败）。
        #[cfg(windows)]
        let rel_text = child_rel.to_string_lossy().replace('\\', "/");
        #[cfg(not(windows))]
        let rel_text = child_rel.to_string_lossy().to_string();
        let meta = entry.metadata()?;
        // Windows 的目录联接（mklink /J）不是符号链接、is_dir() 又为 true，不排除就会
        // 把用户没选中的目录（甚至整盘）递归进清单，成环时还会一路扫到路径过长。
        // 跳过必须留痕：否则用户以为整棵树都发了，实际少了一整棵子树。
        // 用计数而不是每个打一行：node_modules 这类树会有成百上千个链接，逐条打印会刷屏，
        // Windows 右键入口还会把整屏 WARN 塞进错误弹窗。
        if skip_reparse_point(&meta) {
            *skipped_links += 1;
            continue;
        }
        if meta.is_dir() {
            dirs.push(rel_text);
            collect(root, &child_rel, depth + 1, dirs, out, skipped_links)?;
        } else if meta.is_file() {
            // 符号链接等其它类型直接跳过，避免接收端跟随链接写到目标目录之外
            out.push((rel_text, entry.path()));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn file_mode(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode()
}

#[cfg(not(unix))]
fn file_mode(_meta: &fs::Metadata) -> u32 {
    0o644 // Windows 没有 POSIX 权限位，落盘时由系统自行决定
}

/// 符号链接与 Windows 目录联接一律不进清单：既防路径穿越，也防把没选中的目录递归发出去。
///
/// 注意：不要用 `FileTypeExt::is_junction()` —— 它至今是 unstable（`windows_file_type_ext`），
/// 在稳定版 rustc（实测 1.100）上编译不过；`cargo check` 交叉编译走缓存还会掩盖这个错误。
/// 稳定做法：Windows 上符号链接与 junction 都带 FILE_ATTRIBUTE_REPARSE_POINT 位，一并跳过。
fn skip_reparse_point(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn new_txn_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{nanos:x}-{:x}", std::process::id())
}

/// 设备 ID 用名称哈希，重启后保持稳定，便于以后做「已配对设备」表。
pub fn local_device() -> DeviceInfo {
    let name = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "unknown".into());
    let id = hash_bytes(name.as_bytes())[..16].to_string();
    DeviceInfo {
        id,
        name,
        platform: std::env::consts::OS.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_count_matches_hashes() {
        let e = FileEntry {
            id: "f0".into(),
            root_id: "r0".into(),
            rel_path: "a.bin".into(),
            size: (BLOCK_SIZE * 2 + 1) as u64,
            mtime: 0,
            mode: 0o644,
            blake3: String::new(),
            block_hashes: vec![String::new(); 3],
        };
        assert_eq!(e.block_count(), 3);
    }

    /// roots/dirs 之前完全不设上限：64 MiB 清单能塞进上百万条目录，接收端 plan_layout
    /// 每条做一次 canonicalize，CPU/内存被放大到不可用（DoS）。
    #[test]
    fn validate_bounds_caps_roots_and_dirs() {
        let dev = DeviceInfo {
            id: "d".into(),
            name: "n".into(),
            platform: "linux".into(),
        };
        let mut m = Manifest {
            txn_id: "t".into(),
            device: dev,
            roots: vec![],
            files: vec![],
            total_bytes: 0,
            total_files: 0,
        };
        m.roots = (0..5000)
            .map(|i| Root {
                id: format!("r{i}"),
                name: "x".into(),
                mode: "send".into(),
                dirs: vec![],
            })
            .collect();
        assert!(m.validate_bounds().is_err(), "根目录数必须设上限");
        m.roots = vec![Root {
            id: "r0".into(),
            name: "x".into(),
            mode: "send".into(),
            dirs: (0..300_000).map(|_| "d".to_string()).collect(),
        }];
        assert!(m.validate_bounds().is_err(), "目录条数必须设上限");
    }

    /// Unix 上反斜杠是合法文件名字符：collect 不能把它改写成路径分隔符，
    /// 否则发送端按改写后的路径开源文件直接 NotFound，含该文件的整场传输都失败。
    #[cfg(unix)]
    #[test]
    fn backslash_in_filename_is_preserved_on_unix() {
        let dir = plan_test_dir("backslash");
        fs::write(dir.join("a\\b.txt"), b"x").unwrap();
        let m = build_manifest(
            &[dir.clone()],
            DeviceInfo {
                id: "d".into(),
                name: "n".into(),
                platform: "linux".into(),
            },
        )
        .unwrap();
        assert_eq!(m.files[0].rel_path, "a\\b.txt");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_file_has_zero_blocks() {
        let e = FileEntry {
            id: "f0".into(),
            root_id: "r0".into(),
            rel_path: "a.bin".into(),
            size: 0,
            mtime: 0,
            mode: 0o644,
            blake3: String::new(),
            block_hashes: vec![],
        };
        assert_eq!(e.block_count(), 0);
    }

    fn plan_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tc-manifest-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 目录 → 自身根；同父目录的多个文件合并成「以父目录名为根」的一个根。
    #[test]
    fn plan_roots_keeps_dirs_and_groups_files_by_parent() {
        let base = plan_test_dir("plan");
        let album = base.join("相册");
        fs::create_dir_all(&album).unwrap();
        fs::write(album.join("a.jpg"), b"a").unwrap();
        fs::write(album.join("b.jpg"), b"b").unwrap();
        fs::create_dir_all(base.join("视频")).unwrap();
        fs::write(base.join("note.txt"), b"n").unwrap();

        let specs = plan_roots(&[
            album.join("a.jpg"),
            album.join("b.jpg"),
            base.join("note.txt"),
            base.join("视频"),
        ])
        .unwrap();

        // 相册：两个文件合并进同一个根，预置清单有两条
        let album_spec = specs.iter().find(|(n, _, _)| n == "相册").unwrap();
        assert_eq!(album_spec.1, album);
        let mut names: Vec<&str> = album_spec.2.iter().map(|(n, _)| n.as_str()).collect();
        names.sort();
        assert_eq!(names, vec!["a.jpg", "b.jpg"]);

        // note.txt：以父目录名（base 的文件名）为根，预置清单只有它自己
        let base_name = base.file_name().unwrap().to_string_lossy().to_string();
        let note_spec = specs.iter().find(|(n, _, _)| *n == base_name).unwrap();
        assert_eq!(note_spec.2.len(), 1);
        assert_eq!(note_spec.2[0].0, "note.txt");

        // 空目录：作为目录根，预置文件清单为空（后续递归由调用方做）
        let video_spec = specs.iter().find(|(n, _, _)| n == "视频").unwrap();
        assert!(video_spec.2.is_empty());
    }

    /// 既不是文件也不是目录的路径必须明确报错，而不是被静默忽略。
    #[test]
    fn plan_roots_rejects_missing_path() {
        let base = plan_test_dir("plan-missing");
        let err = plan_roots(&[base.join("不存在的文件")]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}
