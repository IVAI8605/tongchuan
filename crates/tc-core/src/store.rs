use crate::frame::BLOCK_SIZE;
use crate::hash::hash_reader;
use crate::manifest::FileEntry;
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// 位图头：`#tc-map v3 <块大小> <文件大小> <源根哈希>`。
/// v2 只有块大小，无法区分「同名同大小但内容不同」的文件；v3 补上文件大小与源根哈希，
/// 四项全部匹配才允许续传，否则旧半成品按不可信处理。
const MAP_HEADER: &str = "#tc-map v3";

fn map_header(entry: &FileEntry) -> String {
    format!(
        "{MAP_HEADER} {BLOCK_SIZE} {} {}\n",
        entry.size, entry.blake3
    )
}

/// 位图头是否与本文件身份一致。只有 v3 且块大小、文件大小、源根哈希全对才算可续传；
/// v2、无头、DONE 标记以及任何一项不符都返回 false。
fn bitmap_matches(text: &str, entry: &FileEntry) -> bool {
    let Some(header) = text.lines().next() else {
        return false;
    };
    let parts: Vec<&str> = header.split_whitespace().collect();
    parts.len() == 5
        && parts[0] == "#tc-map"
        && parts[1] == "v3"
        && parts[2].parse::<usize>().ok() == Some(BLOCK_SIZE)
        && parts[3].parse::<u64>().ok() == Some(entry.size)
        && parts[4].eq_ignore_ascii_case(&entry.blake3)
}

/// 给将被隔离的文件找一个不撞名的后缀。命名规则是 `原文件名.stale-<秒级时间戳>`，
/// 同秒重复时追加 `-2`、`-3`，不覆盖任何已有文件。
fn isolation_target(path: &Path) -> PathBuf {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let base = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "part".into());
    for n in 0..1000u32 {
        let name = if n == 0 {
            format!("{base}.stale-{secs}")
        } else {
            format!("{base}.stale-{secs}-{n}")
        };
        let candidate = path.with_file_name(name);
        if !candidate.exists() {
            return candidate;
        }
    }
    path.with_file_name(format!("{base}.stale-{secs}-overflow"))
}

/// 把文件改名隔离到旁边。不存在时什么也不做；改名失败原样返回错误，由调用方决定是否继续。
fn isolate(path: &Path) -> io::Result<Option<PathBuf>> {
    if !path.exists() {
        return Ok(None);
    }
    let target = isolation_target(path);
    fs::rename(path, &target)?;
    Ok(Some(target))
}

/// v0.19：判断路径是否是程序自己生成的半成品（`.tcpart` 或它的 `.map`）。
/// 删除只允许发生在这个白名单内，防止以后有人拿它当通用删除函数用。
fn is_part_artifact(path: &Path) -> bool {
    path.file_name()
        .map(|n| {
            let n = n.to_string_lossy();
            n.ends_with(".tcpart") || n.ends_with(".map")
        })
        .unwrap_or(false)
}

/// v0.19：精准删除一个半成品残留（状态卡第 2 节 2.1 登记的删除例外）。
/// 只接受调用方传进来的确切路径：不展开目录、不匹配通配符、不递归。
/// 删除前先确认「是半成品文件名且确实存在」，每删一个都留一条带路径与原因的日志。
fn remove_residue(path: &Path, reason: &str) {
    if !is_part_artifact(path) {
        eprintln!("WARN: 拒绝删除非半成品路径 {}", path.display());
        return;
    }
    if !path.is_file() {
        return;
    }
    match fs::remove_file(path) {
        Ok(()) => eprintln!("INFO: v0.19 精准删除残留 {}（{reason}）", path.display()),
        Err(e) => eprintln!("WARN: 残留删除失败 {}（{reason}）: {e}", path.display()),
    }
}

/// 半成品文件 + 已收块位图。两者分开存，进程重启后能从位图直接算出缺口，不用重传整文件。
pub struct PartFile {
    /// 只用于日志和错误信息。Android SAF 下这不是可访问的真实路径，只有 fd 可用。
    pub path: PathBuf,
    pub map_path: PathBuf,
    total_blocks: u32,
    file_size: u64,
    received: HashSet<u32>,
    /// v0.14：句柄改为可释放。小文件成批到达时，同时打开几千个文件会把 fd 用尽
    /// （实测 NAS 上 5000 个小文件触发 Too many open files）。
    file: Option<File>,
    /// 位图追加写句柄：每收一块只 append 一行块号（O(1)），不再整份重写。
    /// 老写法在 250 GB 量级会累计多写约 12 GB（见传输提速-规划 §13.4）。
    /// 解析路径不变——旧格式（排序后的全量块号）与新格式（追加行）都是一行一个数字。
    map_file: Option<File>,
    /// 句柄能否按路径重新打开：`open()` 可以；Android 的 `from_file` 只有 fd，关掉就没了，
    /// 所以那条路径保持常驻（`close_handles` 对它是空操作）。
    reopen_safe: bool,
    /// v0.18：清单里每块的哈希。新写入的块在写之前先比对，比对通过就记为「已验」，
    /// 收尾时不再整份重读；只有续传继承下来的块才需要回读校验。
    block_hashes: Vec<String>,
    verified_on_write: HashSet<u32>,
    /// v0.19：块数 ≤ 1 的小文件不续传。续传最多省下一个块，留下的半成品却更碍事；
    /// 这类文件失败后按状态卡 2.1 的例外精准删除，而不是像多块文件那样改名隔离。
    no_resume: bool,
    /// 源文件最后修改时间（秒）。单块文件写完即完整，直接在这个已打开的句柄上写回，
    /// 省掉收尾阶段为每张照片再 open 一次的元数据开销。
    mtime: i64,
}

impl PartFile {
    pub fn open(dest: &Path, entry: &FileEntry) -> io::Result<Self> {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let map_path = PathBuf::from(format!("{}.map", dest.to_string_lossy()));
        if entry.block_count() <= 1 {
            // v0.19：一块以内的小文件不续传。上次失败留下的半成品与位图没有保留价值，
            // 按状态卡 2.1 的例外精准删除这两个确切路径后整份重传（最多 8 MiB）。
            // 必须在打开 dest 之前做——Windows 下文件仍被句柄占用时删不掉。
            remove_residue(&map_path, "小文件不续传：上次留下的位图");
            remove_residue(dest, "小文件不续传：上次留下的半成品");
        } else if let Ok(text) = fs::read_to_string(&map_path) {
            // v0.17：多块文件仍按位图身份决定能否续传；身份不符先改名隔离，不删除。
            if !text.trim().is_empty() && !bitmap_matches(&text, entry) {
                // 隔离失败不阻断本次传输：最坏情况是覆盖旧半成品，但不会再信任旧位图
                if let Err(e) = isolate(&map_path) {
                    eprintln!("WARN: 旧位图隔离失败 {}: {e}", map_path.display());
                }
                if let Err(e) = isolate(dest) {
                    eprintln!("WARN: 旧半成品隔离失败 {}: {e}", dest.display());
                }
            }
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dest)?;
        let mut part = Self::from_file(file, dest.to_path_buf(), map_path, entry)?;
        // 走真实路径创建的半成品文件，句柄可以随时关掉再按路径重开
        part.reopen_safe = true;
        Ok(part)
    }

    /// Android SAF 入口：文件句柄由宿主（Kotlin）用 openFileDescriptor 拿到后传进来，
    /// 位图另行落在应用私有目录，所以 label 只当标识、map_path 指向真实可写的路径。
    pub fn from_file(
        file: File,
        label: PathBuf,
        map_path: PathBuf,
        entry: &FileEntry,
    ) -> io::Result<Self> {
        let total_blocks = entry.block_count();
        if let Some(parent) = map_path.parent() {
            fs::create_dir_all(parent)?;
        }

        // 位图第一行是头，记录块大小、文件大小与源根哈希。四项全对才允许续传：
        // 块大小变了会按错误偏移写（v0.5.3 的 4→8 MiB）；同名同大小但内容不同的文件
        // 没有根哈希就分不出来，会把旧块当成新文件的进度（v0.17 修的就是这条）。
        // 没有 v3 头或任何一项不符，一律视为不可用——宁可重传，也不能写坏用户文件。
        let mut received = HashSet::new();
        let mut map_usable = false;
        // v0.19：小文件不续传。SAF 入口只有 fd、没有可删除的半成品路径，
        // 所以这里只把旧位图当不可用，数据整份重收（最多一个块），随后重写位图头覆盖旧内容。
        let no_resume = total_blocks <= 1;
        let text = fs::read_to_string(&map_path).unwrap_or_default();
        if !no_resume && !text.trim().is_empty() {
            if bitmap_matches(&text, entry) {
                let mut valid = true;
                for line in text.lines().skip(1) {
                    match line.trim().parse::<u32>() {
                        Ok(i) if i < total_blocks => {
                            received.insert(i);
                        }
                        _ => {
                            valid = false;
                            break;
                        }
                    }
                }
                if !valid {
                    received.clear();
                } else {
                    map_usable = true;
                }
            } else {
                // SAF 入口拿不到可改名的半成品路径，只能先把位图隔离；数据本身会按缺块全量覆盖
                if let Err(e) = isolate(&map_path) {
                    eprintln!("WARN: 旧位图隔离失败 {}: {e}", map_path.display());
                }
            }
        }
        // 续传长度自洽检查（不再按对端声明的 size 预分配，理由见下）：
        // 块一律按绝对偏移写，所以「已收块的最大下标」对应的文件长度是必须存在的下界。
        // 若半成品被截断（len < 下界）或异常变大（len > 声明），放弃续传、清空位图重头收；
        // 数据安全由收尾全量哈希校验兜底，绝不把可能缺块的半成品当可续传。
        if !received.is_empty() {
            let max_recv = received.iter().copied().max().unwrap_or(0) as u64;
            let need_len = ((max_recv + 1) * BLOCK_SIZE as u64).min(entry.size);
            let len = file.metadata()?.len();
            if len > entry.size || len < need_len {
                received.clear();
                map_usable = false;
            }
        }
        // 不续传就把半成品截断到 0：块按绝对偏移写只覆盖 0..size，
        // 旧 .tcpart 比本次声明更长时尾部旧内容会留下来，最终交付一个「偏长」的坏文件。
        if received.is_empty() {
            file.set_len(0)?;
        }
        // 位图不可用时先重写头：否则新的追加行会接在 "DONE" 或旧块号后面，
        // 下次启动解析仍然失败，看起来像「每次都要重传」。
        // v0.22：单块小文件不续传，连位图都不建——位图只在多块续传时才有价值，
        // 为每张照片建一个 .map 再删掉纯属浪费元数据事务。
        let map_file = if no_resume {
            None
        } else {
            if !map_usable {
                fs::write(&map_path, map_header(entry))?;
            }
            // 追加句柄常驻，避免每块重复 open/close；写入量从 O(块数) 降到每块一行
            Some(
                OpenOptions::new()
                    .append(true)
                    .create(true)
                    .open(&map_path)?,
            )
        };

        // 不按对端声明的 size 预分配：那会让一个 8TiB 的恶意声明在非稀疏文件系统
        // （exFAT / 部分 FUSE/SAF 后端）上直接写满磁盘。块按绝对偏移写、最后一块写完整文件
        // 长度自然正确；续传的长度自洽性已在上面按「已收块下界」单独校验。

        Ok(Self {
            path: label,
            map_path,
            total_blocks,
            file_size: entry.size,
            received,
            file: Some(file),
            map_file,
            // 默认按「句柄不可重开」处理，由 open() 显式打开这个能力
            reopen_safe: false,
            block_hashes: entry.block_hashes.clone(),
            verified_on_write: HashSet::new(),
            no_resume,
            mtime: entry.mtime,
        })
    }

    /// v0.22：单块小文件的懒创建入口。只准备内存里的元数据，不碰磁盘——
    /// 不建 `.tcpart`、不建 `.map`、不预分配。真正的文件在收到第一块（也就是唯一一块）
    /// 时由 `write_block` 里的 `ensure_file` 一次性建立并写完。
    ///
    /// 这样做把「上万个照片文件开局就各建两套空文件」这个纯浪费的元数据风暴去掉了：
    /// 原来每个 ≤1 块的文件要经历 建.tcpart + 建.map + 写位图头 + 追加一行 + 改名 + 删.map
    /// 约 6 次元数据事务，现在只剩 建.tcpart + 写块 + 改名 三次。
    ///
    /// 只用于 `block_count() <= 1` 的文件；多块文件仍走 `open()`，保留位图续传能力。
    pub fn prepare(part_path: &Path, entry: &FileEntry) -> io::Result<Self> {
        debug_assert!(entry.block_count() <= 1, "prepare 只用于单块小文件");
        let map_path = PathBuf::from(format!("{}.map", part_path.to_string_lossy()));
        // 与 v0.19 一致：上次失败留下的半成品/位图无续传价值，按状态卡 2.1 例外精准删除。
        remove_residue(&map_path, "单块懒创建：上次留下的位图");
        remove_residue(part_path, "单块懒创建：上次留下的半成品");
        if let Some(parent) = part_path.parent() {
            fs::create_dir_all(parent)?;
        }
        // 0 字节文件没有任何块，write_block 永远不会被调用，也就永远走不到 ensure_file。
        // 这里先把空的 .tcpart 建出来，否则 finalize 的 sync_before_finalize 按路径重开会 NotFound，
        // 把整场接收判成失败（空文件很常见：.gitkeep、空占位文件）。
        if entry.size == 0 {
            File::create(part_path)?;
        }
        Ok(Self {
            path: part_path.to_path_buf(),
            map_path,
            total_blocks: entry.block_count(),
            file_size: entry.size,
            received: HashSet::new(),
            file: None,
            map_file: None,
            reopen_safe: true,
            block_hashes: entry.block_hashes.clone(),
            verified_on_write: HashSet::new(),
            no_resume: true,
            mtime: entry.mtime,
        })
    }

    pub fn has(&self, idx: u32) -> bool {
        self.received.contains(&idx)
    }

    pub fn missing(&self) -> Vec<u32> {
        (0..self.total_blocks)
            .filter(|i| !self.received.contains(i))
            .collect()
    }

    pub fn complete(&self) -> bool {
        self.received.len() as u32 == self.total_blocks
    }

    /// v0.14：释放这个半成品文件占用的句柄，位图与已收块状态都保留。
    /// 只有能按路径重开的场合才真正关闭；Android 的 fd 一关就回不来了，那里保持常驻。
    pub fn close_handles(&mut self) {
        if self.reopen_safe {
            self.file = None;
            self.map_file = None;
        }
    }

    /// v0.17：校验失败时作废这个文件的半成品与位图。
    /// v0.19：小文件（≤1 块）例外——不续传，直接精准删除这两个确切路径（状态卡 2.1），
    /// 因为重传成本最多一个块，留着半成品只是占空间；多块文件仍按 v0.17 改名隔离，可人工找回。
    /// SAF 场景半成品只有 fd、无法按路径处理，这里只处理可写的位图。
    pub fn invalidate(&mut self) -> io::Result<()> {
        self.map_file = None;
        if self.no_resume {
            // 先释放句柄：Windows 下文件仍被打开时删不掉
            if self.reopen_safe {
                self.file = None;
            }
            remove_residue(&self.map_path, "小文件校验或落盘失败");
            if self.reopen_safe {
                remove_residue(&self.path, "小文件校验或落盘失败");
            }
            return Ok(());
        }
        let mut first_err = None;
        if let Err(e) = isolate(&self.map_path) {
            first_err = Some(e);
        }
        if self.reopen_safe {
            // 先释放句柄：Windows 下文件仍被打开时改名会失败
            self.file = None;
            if let Err(e) = isolate(&self.path) {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn ensure_file(&mut self) -> io::Result<&mut File> {
        if self.file.is_none() {
            // v0.22：带 create —— 懒创建路径下，单块小文件的 .tcpart 在收到第一块时才真正建立。
            // 多块续传场景中文件本就存在（open() 已建），create 对已存在文件无副作用。
            // truncate(false)：续传时必须保留已有块，绝不能截断。
            self.file = Some(
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(&self.path)?,
            );
        }
        Ok(self.file.as_mut().expect("just opened"))
    }

    pub fn write_block(&mut self, idx: u32, data: &[u8]) -> io::Result<()> {
        if idx >= self.total_blocks {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "block index out of range",
            ));
        }
        let expected = expected_len(idx, self.total_blocks, self.file_size);
        if data.len() != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "block {idx} length mismatch: got {}, want {expected}",
                    data.len()
                ),
            ));
        }
        // v0.18：清单带了每块哈希时，写之前先比对。对不上就拒收这一块，
        // 不让坏数据落盘；对上则记入「已验」，收尾不用再整份重读。
        if let Some(want) = self.block_hashes.get(idx as usize) {
            if !crate::hash::hash_bytes(data).eq_ignore_ascii_case(want) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("block {idx} hash mismatch"),
                ));
            }
            self.verified_on_write.insert(idx);
        }
        {
            let file = self.ensure_file()?;
            file.seek(SeekFrom::Start(idx as u64 * BLOCK_SIZE as u64))?;
            file.write_all(data)?;
            file.flush()?;
        }
        self.received.insert(idx);
        if self.no_resume {
            // v0.22：单块文件写完即完整，不必建位图（本来就不续传）；
            // 顺手在这个已打开的句柄上写回源 mtime，省掉收尾阶段的一次 reopen。
            self.apply_mtime_handle();
            Ok(())
        } else {
            self.append_map(idx)
        }
    }

    /// 在已打开的写句柄上直接设置修改时间。失败只忽略——时间不对不等于数据错，
    /// 与 Store::apply_mtime 的「写不进去只记日志」口径一致。
    fn apply_mtime_handle(&mut self) {
        if let Some(when) = safe_mtime(self.mtime) {
            if let Some(f) = self.file.as_mut() {
                let _ = f.set_times(fs::FileTimes::new().set_modified(when));
            }
        }
    }

    /// 每收一块只追加一行块号。断电/被杀后仍能从缺口续传；
    /// 最坏情况是丢掉最后一行，代价只是重传那一个 4 MiB 块，不影响正确性。
    fn append_map(&mut self, idx: u32) -> io::Result<()> {
        // 句柄被释放过就按位图路径重新追加打开；SAF 场景不释放，这里不会触发
        if self.map_file.is_none() && self.reopen_safe {
            self.map_file = Some(
                OpenOptions::new()
                    .append(true)
                    .create(true)
                    .open(&self.map_path)?,
            );
        }
        if let Some(f) = self.map_file.as_mut() {
            f.write_all(format!("{idx}\n").as_bytes())?;
            f.flush()?;
        }
        Ok(())
    }

    /// 块哈希 + 整文件根哈希双重校验；不靠肉眼看文件大小。
    /// 必须复用已经打开的句柄回读：SAF 只有 fd，没有可以再 open 一次的路径。
    /// v0.18 Merkle 分段校验：清单每块哈希齐全时，只回读「不是本次写入」的块。
    /// 本次写入的块已在落盘前逐块比对过，不再整份重读；续传继承下来的块必须回读，
    /// 因为磁盘上的旧数据不在本次控制范围内。
    /// 清单没有块哈希（极老发送端）时退回整文件 root 校验，保证仍能互通。
    pub fn verify(&mut self, entry: &FileEntry) -> io::Result<()> {
        if !self.complete() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not all blocks received",
            ));
        }
        if !self.block_hashes.is_empty() {
            if self.block_hashes.len() as u32 != self.total_blocks {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "block count mismatch",
                ));
            }
            let mut pending: Vec<u32> = self
                .received
                .iter()
                .copied()
                .filter(|i| !self.verified_on_write.contains(i))
                .collect();
            pending.sort_unstable();
            for idx in pending {
                let want_len = expected_len(idx, self.total_blocks, self.file_size);
                let mut buf = vec![0u8; want_len];
                let file = self.ensure_file()?;
                file.seek(SeekFrom::Start(idx as u64 * BLOCK_SIZE as u64))?;
                file.read_exact(&mut buf)?;
                let want = self.block_hashes[idx as usize].clone();
                if !crate::hash::hash_bytes(&buf).eq_ignore_ascii_case(&want) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("block {idx} hash mismatch"),
                    ));
                }
            }
            // 块哈希只覆盖 0..size，旧半成品多出来的尾巴不会进任何哈希；
            // 这里补一次真实长度校验，避免把「内容对但偏长」的文件当成功交付。
            let len = self.ensure_file()?.metadata()?.len();
            if len != self.file_size {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("file size mismatch: got {len}, want {}", self.file_size),
                ));
            }
            return Ok(());
        }
        let file = self.ensure_file()?;
        let len = file.metadata()?.len();
        file.seek(SeekFrom::Start(0))?;
        let (root, _) = hash_reader(file)?;
        if root != entry.blake3 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "root hash mismatch",
            ));
        }
        if len != self.file_size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("file size mismatch: got {len}, want {}", self.file_size),
            ));
        }
        // 走到这里说明 entry.block_hashes 为空（极老发送端），root 哈希已覆盖全部内容。
        // 不能再拿 blocks 与空的 entry.block_hashes 比块数/逐块比——非空文件必然失败。
        Ok(())
    }

    /// 收尾前把数据和目录项真正刷到盘。
    /// 为什么必须：`flush()` 对未套 BufWriter 的 `File` 是空操作，`hard_link/rename`
    /// 只保证「名字出现」，不保证「内容已落稳」。掉电/掉盘时可能出现「正式文件名在、
    /// 内容却为 0 或半截」——UI 和历史都记成功，用户以为存好了，实际丢了。
    /// 句柄可能已被 close_handles 关掉（每块写完都关），这时按路径重开只为 fsync。
    fn sync_before_finalize(&mut self) -> io::Result<()> {
        let synced = if let Some(f) = self.file.as_ref() {
            f.sync_all()
        } else if self.reopen_safe {
            // Windows 的 FlushFileBuffers 要求句柄带写权限，只读句柄会直接返回
            // ERROR_ACCESS_DENIED(5)，导致每个文件都在收尾刷盘这步被判失败。
            // 这里按可写方式重开（文件本来就是自己创建的半成品），别退化成只读。
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(&self.path)
                .and_then(|f| f.sync_all())
        } else {
            // SAF：数据由宿主直接写进正式文档，Rust 侧拿不到可 fsync 的句柄
            Ok(())
        };
        synced?;
        // 目录项也要 fsync，否则改名/建链后掉电，目录里可能看不到这个文件（best-effort）
        if let Some(dir) = self.path.parent() {
            if let Ok(d) = File::open(dir) {
                let _ = d.sync_all();
            }
        }
        Ok(())
    }

    /// 目录项刷盘：`hard_link` / `rename` / `remove_file` 只保证名字在内存里换了，
    /// 掉电后目录可能还没落盘——极端情况是「正式名没留下、.tcpart 却已删掉」，用户就丢件。
    /// 改名/删源之后再刷一次父目录（best-effort；Windows 上 File::open 目录会失败，直接跳过）。
    fn sync_parent_dir(path: &Path) {
        if let Some(dir) = path.parent() {
            if let Ok(d) = File::open(dir) {
                let _ = d.sync_all();
            }
        }
    }

    /// 校验通过后才改成正式文件名；同名时加 (n)，默认永不覆盖。
    ///
    /// 不覆盖必须由「落盘」本身保证，不能只靠先 `exists()` 再 `rename`：两个会话可能同时
    /// 选中同一个 `xxx (n)` 名字，POSIX `rename` 遇已存在目标会原子替换 → 静默覆盖别人的文件。
    /// 这里先用 `hard_link`（目标已存在则失败，同一文件系统上原子）占住名字再删源；
    /// 文件系统不支持硬链接时退回 rename（极少数，且此时仍在会话级 PathClaims 保护下）。
    pub fn finalize(&mut self, final_path: &Path) -> io::Result<PathBuf> {
        // 先把数据/目录项刷盘，再改正式名——避免「名字在、内容没落稳」被当成功
        self.sync_before_finalize()?;
        let mut target = unique_path(final_path);
        for _ in 0..1000 {
            match std::fs::hard_link(&self.path, &target) {
                Ok(()) => {
                    let _ = std::fs::remove_file(&self.path);
                    self.drop_map()?;
                    Self::sync_parent_dir(&target);
                    return Ok(target);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    // 别人抢先占了这个名字，换下一个 (n) 重试
                    target = unique_path(&target);
                }
                Err(_) => {
                    // 跨设备/不支持硬链接：退回 rename。此路径有会话级声明兜底，且是少数情况。
                    fs::rename(&self.path, &target)?;
                    self.drop_map()?;
                    Self::sync_parent_dir(&target);
                    return Ok(target);
                }
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "无法为文件找到不冲突的落盘名（1000 次重试仍被占用）",
        ))
    }

    /// 强制重传（v0.12）：本次文件保留源文件名，目标位置的同名旧文件按 `(n)` 改名让位。
    ///
    /// 顺序刻意是「先给旧文件找好空闲名字 → 改名 → 再把新文件放到原名」：
    /// 任何一步失败都不会让用户原有的文件消失；新文件放不到原名时把旧文件改回去，
    /// 最多是这次传输失败，不会丢数据。
    pub fn finalize_aside(&mut self, final_path: &Path) -> io::Result<PathBuf> {
        // 同上：改名让位前先把新文件内容刷盘
        self.sync_before_finalize()?;
        if final_path.exists() {
            let aside = unique_path(final_path);
            fs::rename(final_path, &aside)?;
            if let Err(e) = fs::rename(&self.path, final_path) {
                // 回滚也失败时不能静默：旧文件现在停在 aside 路径，用户会以为原文件没了。
                // 文件都还在盘上（可恢复），但必须把 aside 的位置报出去，让用户能找回。
                let rollback = fs::rename(&aside, final_path);
                return Err(io::Error::new(
                    e.kind(),
                    format!(
                        "put new file at {}: {e}; old file kept at {} (rollback: {:?})",
                        final_path.display(),
                        aside.display(),
                        rollback.err()
                    ),
                ));
            }
        } else {
            fs::rename(&self.path, final_path)?;
        }
        self.drop_map()?;
        Self::sync_parent_dir(final_path);
        Ok(final_path.to_path_buf())
    }

    /// SAF 下宿主已经把数据直接写进了正式文档，Rust 侧无法 rename，只能刷新并标记完成。
    pub fn finish_in_place(&mut self) -> io::Result<()> {
        // SAF 场景句柄常驻；桌面路径若已释放句柄，数据在 flush 时已交给系统，这里跳过即可
        if let Some(f) = self.file.as_mut() {
            f.sync_all()?;
        }
        self.drop_map()
    }

    /// v0.17.1：成功后把位图删掉，不在用户目录里留 `.tcpart.map`。
    /// 这是程序自己生成的临时元数据，不是用户文件；删除失败不阻断交付（数据已经改名落盘），
    /// 只把错误交给调用方决定是否记日志。
    fn drop_map(&mut self) -> io::Result<()> {
        self.map_file = None;
        match fs::remove_file(&self.map_path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
}

/// 接收端落盘后端。
/// 桌面和 NAS 有真实路径，建目录、改名都是本地操作；Android 走 SAF，只有 fd，
/// 建目录与命名由宿主负责，Rust 侧只承接「按块写 + 校验 + 标记完成」。
/// 把这层差异收在一个 trait 里，会话状态机本身不必感知平台。
pub trait Store {
    fn make_dirs(&self, dirs: &[PathBuf]) -> io::Result<()>;
    fn open_part(&mut self, part_path: &Path, entry: &FileEntry) -> io::Result<PartFile>;
    /// v0.22：为「一块以内」的小文件懒创建半成品（不碰磁盘，收块时才落盘）。
    /// 默认退回 eager 的 open_part，保证其它后端不实现时行为不变、仍能正确工作。
    fn prepare_part(&mut self, part_path: &Path, entry: &FileEntry) -> io::Result<PartFile> {
        self.open_part(part_path, entry)
    }
    /// 返回最终落点的展示用标识（SAF 下是文档 URI 或相对路径）。
    fn finalize(&mut self, part: &mut PartFile, final_path: &Path) -> io::Result<String>;
    /// 强制重传：同名旧文件改名让位，本次文件占源文件名。
    /// 只有路径后端能做改名；让位语义没法在 SAF 上兑现时退回普通收尾，绝不覆盖已有文件。
    fn finalize_aside(&mut self, part: &mut PartFile, final_path: &Path) -> io::Result<String> {
        self.finalize(part, final_path)
    }

    /// v0.19：收尾后把源文件的最后修改时间写回落盘文件。
    /// 写不进去只记日志、不影响交付（时间不对不等于数据错），SAF 没有真实路径，默认什么都不做。
    fn apply_mtime(&mut self, _final_path: &Path, _mtime: i64) {}
}

/// 默认后端：路径可用的一切平台（Windows / Linux / NAS）。
pub struct PathStore;

impl Store for PathStore {
    fn make_dirs(&self, dirs: &[PathBuf]) -> io::Result<()> {
        for d in dirs {
            fs::create_dir_all(d)?;
        }
        Ok(())
    }

    fn open_part(&mut self, part_path: &Path, entry: &FileEntry) -> io::Result<PartFile> {
        PartFile::open(part_path, entry)
    }

    fn prepare_part(&mut self, part_path: &Path, entry: &FileEntry) -> io::Result<PartFile> {
        PartFile::prepare(part_path, entry)
    }

    fn finalize(&mut self, part: &mut PartFile, final_path: &Path) -> io::Result<String> {
        Ok(part.finalize(final_path)?.to_string_lossy().to_string())
    }

    fn finalize_aside(&mut self, part: &mut PartFile, final_path: &Path) -> io::Result<String> {
        Ok(part
            .finalize_aside(final_path)?
            .to_string_lossy()
            .to_string())
    }

    /// v0.19：改名的目标文件名可能因同名让位而带 `(n)`，所以按调用方传回的真实路径写时间。
    /// 文件不存在说明这是 SAF 的伪标识，静默跳过，避免安卓端日志被警告刷满。
    fn apply_mtime(&mut self, final_path: &Path, mtime: i64) {
        if !final_path.is_file() {
            return;
        }
        let Some(when) = safe_mtime(mtime) else {
            return;
        };
        let times = fs::FileTimes::new().set_modified(when);
        let result = OpenOptions::new()
            .write(true)
            .open(final_path)
            .and_then(|f| f.set_times(times));
        if let Err(e) = result {
            eprintln!("WARN: 写回文件时间失败 {}: {e}", final_path.display());
        }
    }
}

fn expected_len(idx: u32, total_blocks: u32, file_size: u64) -> usize {
    if idx + 1 < total_blocks {
        BLOCK_SIZE
    } else {
        (file_size - idx as u64 * BLOCK_SIZE as u64) as usize
    }
}

pub fn unique_path(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = path.extension().and_then(|s| s.to_str());
    for n in 1..10_000u32 {
        let name = match ext {
            Some(e) => format!("{stem} ({n}).{e}"),
            None => format!("{stem} ({n})"),
        };
        let candidate = path.with_file_name(name);
        if !candidate.exists() {
            return candidate;
        }
    }
    // 兜底：原写法直接返回 `{stem}-{pid}`，不检查是否已被占用。finalize_aside 用 rename 会把
    // 已存在的同名文件静默覆盖（违反「绝不覆盖」）。这里带上纳秒并**循环确认不存在**才返回。
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    for k in 0..1000u32 {
        let name = match ext {
            Some(e) => format!("{stem} ({}-{nanos}-{k}).{e}", std::process::id()),
            None => format!("{stem} ({}-{nanos}-{k})", std::process::id()),
        };
        let candidate = path.with_file_name(name);
        if !candidate.exists() {
            return candidate;
        }
    }
    // 极端情况下仍找不到：返回一个极不可能存在的名字，让上层 create/hard_link 报错而非覆盖
    path.with_file_name(format!("{stem}-{}-{nanos}-x", std::process::id()))
}

/// 读整个 .tcpart 做校验时用；单独留个函数是为了让测试也能验证位图内容。
pub fn read_map_text(path: &Path) -> io::Result<String> {
    let mut s = String::new();
    File::open(path)?.read_to_string(&mut s)?;
    Ok(s)
}

/// 对端可控的 mtime 若超出可表示范围（如 i64::MAX），`UNIX_EPOCH + Duration::from_secs` 在
/// Windows（FILETIME u64）上会溢出并 panic。这里把时间钳到 [0, 现在+10 年]，
/// 负数或异常大值直接返回 None（跳过写回），绝不 panic。
fn safe_mtime(mtime: i64) -> Option<std::time::SystemTime> {
    if mtime < 0 {
        return None;
    }
    let now = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs();
    const TEN_YEARS: u64 = 10 * 365 * 24 * 3600;
    let secs = (mtime as u64).min(now.saturating_add(TEN_YEARS));
    UNIX_EPOCH.checked_add(std::time::Duration::from_secs(secs))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// v0.18：写之前逐块比对，坏块直接拒收，不会落盘。
    #[test]
    fn merkle_rejects_wrong_block_before_write() {
        let dir = std::env::temp_dir().join(format!("tc-store-merkle-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("a.bin.tcpart");
        let entry = sample_entry(16);
        let mut p = PartFile::open(&dest, &entry).unwrap();
        let err = p.write_block(0, &[9u8; 16]).unwrap_err();
        assert!(err.to_string().contains("hash mismatch"));
        assert!(!p.has(0), "拒收的块不能记成已收");
    }

    /// v0.18：续传继承下来的块必须回读校验；本次写入的块不重复读。
    #[test]
    fn merkle_checks_inherited_blocks_only() {
        let dir = std::env::temp_dir().join(format!("tc-store-merkle2-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("a.bin.tcpart");
        let size = BLOCK_SIZE as u64 + 10;
        let entry = sample_entry(size);
        {
            let mut p = PartFile::open(&dest, &entry).unwrap();
            p.write_block(0, &vec![7u8; BLOCK_SIZE]).unwrap();
        }
        // 模拟上次落盘的数据已经坏了：继承块不能盲信
        let mut data = fs::read(&dest).unwrap();
        data[..8].fill(0xff);
        fs::write(&dest, &data).unwrap();

        let mut p = PartFile::open(&dest, &entry).unwrap();
        p.write_block(1, &[7u8; 10]).unwrap();
        let err = p.verify(&entry).unwrap_err();
        assert!(err.to_string().contains("block 0"), "应指出坏的是继承块");
    }

    /// 回归（Windows 语义）：close_handles 之后 finalize 必须仍能成功。
    /// 收尾刷盘会把句柄重新打开；Windows 的 FlushFileBuffers 要求写权限，
    /// 按只读重开会报 ERROR_ACCESS_DENIED(5)，整个文件就被判失败。
    #[test]
    fn finalize_succeeds_after_handles_are_closed() {
        let dir = std::env::temp_dir().join(format!("tc-store-finalize-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let part = dir.join("a.bin.tcpart");
        let entry = sample_entry(16);
        let mut p = PartFile::open(&part, &entry).unwrap();
        p.write_block(0, &[7u8; 16]).unwrap();
        p.verify(&entry).unwrap();
        p.close_handles();
        let saved = p.finalize(&dir.join("a.bin")).unwrap();
        assert!(saved.exists());
        assert_eq!(fs::read(&saved).unwrap(), vec![7u8; 16]);
        let _ = fs::remove_dir_all(&dir);
    }

    fn sample_entry(size: u64) -> FileEntry {
        sample_entry_with(7u8, size)
    }
    fn sample_entry_with(byte: u8, size: u64) -> FileEntry {
        let data = vec![byte; size as usize];
        let (blake3, block_hashes) = crate::hash::hash_reader(&data[..]).unwrap();
        FileEntry {
            id: "f0".into(),
            root_id: "r0".into(),
            rel_path: "a.bin".into(),
            size,
            mtime: 0,
            mode: 0o644,
            blake3,
            block_hashes,
        }
    }

    /// v1.6.2：不再按对端声明 size 预分配（防非稀疏文件系统被 8TiB 声明写满盘）。
    /// 这条测试守住两件事：① 不预分配也能正确续传（按绝对偏移写，缺块按位图补齐）；
    /// ② 半成品被截断到「已收块下界」以下时，必须放弃续传、全量重收，绝不把缺块半成品当可续传。
    #[test]
    fn resume_without_preallocation_and_discard_on_truncation() {
        let dir = std::env::temp_dir().join(format!("tc-noprealloc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let size = BLOCK_SIZE as u64 * 2 + 10; // 三块：8MiB / 8MiB / 10 字节
        let entry = sample_entry(size);
        let part = dir.join("a.bin.tcpart");

        // 第一场：乱序写块 0 与块 2，中间留洞；不预分配
        {
            let mut p = PartFile::open(&part, &entry).unwrap();
            p.write_block(0, &vec![7u8; BLOCK_SIZE]).unwrap();
            p.write_block(2, &vec![7u8; 10]).unwrap();
            assert_eq!(p.missing(), vec![1u32], "乱序写完应只缺块 1");
        }
        // 重开续传：长度自洽（max 已收块=2 的下界 = 全文件长度），只缺块 1
        {
            let p = PartFile::open(&part, &entry).unwrap();
            assert_eq!(p.missing(), vec![1u32], "未预分配也必须能续传，只缺中间块");
        }
        // 把半成品截断到 1KiB：低于已收块下界 → 判定不可信，放弃续传、三块全缺
        {
            let f = fs::OpenOptions::new().write(true).open(&part).unwrap();
            f.set_len(1024).unwrap();
        }
        {
            let p = PartFile::open(&part, &entry).unwrap();
            assert_eq!(p.missing().len(), 3, "被截断的半成品必须放弃续传、全量重收");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// 极老发送端的清单没有块哈希：整文件 root 校验必须过，不能被「块数对不上 entry.block_hashes」误杀。
    #[test]
    fn verify_accepts_legacy_entry_without_block_hashes() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("tc-store-legacy-{unique}"));
        fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("legacy.bin.tcpart");
        let size = BLOCK_SIZE as u64 + 10;
        let mut entry = sample_entry(size);
        entry.block_hashes.clear();
        let data = vec![7u8; size as usize];

        let mut p = PartFile::open(&dest, &entry).unwrap();
        assert_eq!(p.missing().len(), 2);
        p.write_block(0, &data[..BLOCK_SIZE]).unwrap();
        p.write_block(1, &data[BLOCK_SIZE..]).unwrap();
        p.verify(&entry)
            .expect("无块哈希的老发送端，root 一致就该校验通过");
    }

    #[test]
    fn resume_reads_existing_bitmap() {
        let dir = std::env::temp_dir().join(format!("tc-store-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("a.bin.tcpart");
        // v0.19 起小文件不续传，这里必须用多块文件验证位图续传仍然有效
        let entry = sample_entry(BLOCK_SIZE as u64 + 10);
        {
            let mut p = PartFile::open(&dest, &entry).unwrap();
            assert_eq!(p.missing().len(), 2);
            p.write_block(0, &vec![7u8; BLOCK_SIZE]).unwrap();
        }
        // 重新打开应继承第 0 块，只差最后一块
        let p = PartFile::open(&dest, &entry).unwrap();
        assert!(!p.complete());
        assert_eq!(p.missing(), vec![1]);
    }

    /// 模拟 Android SAF：文件由外部创建好，只把句柄交进来，位图落在另一个目录。
    /// 这条用例是 v0.4 能否在没有真实路径时正常收文件的最低验证。
    #[test]
    fn from_file_accepts_foreign_handle_and_verifies_in_place() {
        let dir = std::env::temp_dir().join(format!("tc-store-fd-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("文档.bin");
        let map = dir.join("maps").join("文档.bin.map");
        let entry = sample_entry(16);

        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&target)
            .unwrap();
        let mut p = PartFile::from_file(f, target.clone(), map.clone(), &entry).unwrap();
        p.write_block(0, &[7u8; 16]).unwrap();
        assert!(p.complete());
        p.verify(&entry).unwrap();
        p.finish_in_place().unwrap();
        assert_eq!(fs::read(&target).unwrap(), vec![7u8; 16]);
        assert!(!map.exists(), "v0.17.1：SAF 完成路径也不应留下位图");
    }

    /// 位图改成追加写后：行数应等于写入次数（含重复块），集合仍按唯一块号算。
    #[test]
    fn bitmap_appends_one_line_per_block() {
        let dir = std::env::temp_dir().join(format!("tc-store-add-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("a.bin.tcpart");
        let map = PathBuf::from(format!("{}.map", dest.to_string_lossy()));
        let size = BLOCK_SIZE as u64 * 2 + 10;
        let entry = sample_entry(size);
        let mut p = PartFile::open(&dest, &entry).unwrap();
        p.write_block(0, &vec![7u8; BLOCK_SIZE]).unwrap();
        p.write_block(1, &vec![7u8; BLOCK_SIZE]).unwrap();
        // 重复写同一块（续传后重传）：追加第二行，但集合里仍只有一个 1
        p.write_block(1, &vec![7u8; BLOCK_SIZE]).unwrap();
        drop(p);

        let text = read_map_text(&map).unwrap();
        assert_eq!(text.lines().count(), 4, "头 + 每块一行");
        assert!(text.starts_with(MAP_HEADER), "位图必须带块大小头");
        let p = PartFile::open(&dest, &entry).unwrap();
        assert!(!p.complete());
        assert_eq!(p.missing(), vec![2]);
    }

    /// v0.5.2 及更早的位图没有头、且块是 4 MiB。块号含义已经不同，
    /// 必须整份丢弃重传——按旧块号续传会写到错误偏移，那是数据损坏。
    #[test]
    fn legacy_bitmap_without_header_is_discarded() {
        let dir = std::env::temp_dir().join(format!("tc-store-legacy-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("a.bin.tcpart");
        let map = PathBuf::from(format!("{}.map", dest.to_string_lossy()));
        let size = BLOCK_SIZE as u64 * 2 + 10;
        let entry = sample_entry(size);
        fs::write(&dest, vec![7u8; size as usize]).unwrap();
        fs::write(&map, "0\n1\n").unwrap();

        let p = PartFile::open(&dest, &entry).unwrap();
        assert_eq!(p.missing().len(), 3, "无头旧位图必须整份重传");
    }

    /// v0.17：同名同大小但源根哈希不同，必须拒绝续传，把旧半成品与位图改名隔离后整份重传。
    #[test]
    fn same_size_different_hash_isolates_old_part() {
        let dir = std::env::temp_dir().join(format!("tc-store-ident-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("a.bin.tcpart");
        let map = PathBuf::from(format!("{}.map", dest.to_string_lossy()));
        let size = BLOCK_SIZE as u64 * 2 + 10;
        let old = sample_entry_with(7, size);
        let new = sample_entry_with(9, size);

        // 先按旧身份写满一块，留下可被误信的位图与半成品
        {
            let mut p = PartFile::open(&dest, &old).unwrap();
            p.write_block(0, &vec![7u8; BLOCK_SIZE]).unwrap();
        }
        assert!(map.exists() && dest.exists());

        let p = PartFile::open(&dest, &new).unwrap();
        assert_eq!(p.missing().len(), 3, "身份不符必须整份重传");
        // 旧的同名文件已被改名，原名位置是这次新建的 v3 位图与空半成品
        let text = fs::read_to_string(&map).unwrap();
        assert!(text.contains(&new.blake3), "新位图必须带本次源根哈希");
        assert!(!text.contains(&old.blake3), "旧身份不能留在当前位图里");
        let stale: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(".stale-"))
            .collect();
        assert_eq!(stale.len(), 2, "半成品与位图各留一份可找回的隔离副本");
    }

    /// 校验失败时作废：多块文件的 invalidate 仍按 v0.17 把半成品与位图改名隔离。
    #[test]
    fn invalidate_moves_part_and_bitmap_aside() {
        let dir = std::env::temp_dir().join(format!("tc-store-inv-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("a.bin.tcpart");
        let map = PathBuf::from(format!("{}.map", dest.to_string_lossy()));
        // 多块文件走隔离路径；小文件的删除路径见下一个用例
        let entry = sample_entry(BLOCK_SIZE as u64 + 10);

        let mut p = PartFile::open(&dest, &entry).unwrap();
        p.write_block(0, &vec![7u8; BLOCK_SIZE]).unwrap();
        p.invalidate().unwrap();
        assert!(!dest.exists());
        assert!(!map.exists());
        let stale = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".stale-"))
            .count();
        assert_eq!(stale, 2, "多块文件仍要留下可人工找回的隔离副本");

        let p = PartFile::open(&dest, &entry).unwrap();
        assert_eq!(p.missing().len(), 2, "作废后不能继承旧进度");
    }

    /// v0.19：一块以内的小文件失败后精准删除残留，不产生 .stale 副本。
    #[test]
    fn small_file_failure_deletes_residue() {
        let dir = std::env::temp_dir().join(format!("tc-store-small-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("a.bin.tcpart");
        let map = PathBuf::from(format!("{}.map", dest.to_string_lossy()));
        let entry = sample_entry(16);

        let mut p = PartFile::open(&dest, &entry).unwrap();
        p.write_block(0, &[7u8; 16]).unwrap();
        p.invalidate().unwrap();
        assert!(!dest.exists(), "小文件半成品必须被精准删除");
        assert!(!map.exists(), "小文件位图必须被精准删除");
        let stale = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".stale-"))
            .count();
        assert_eq!(stale, 0, "小文件不做改名隔离");
    }

    /// v0.19：小文件上次失败的残留会在下次打开时被精准删除，并从零开始收。
    #[test]
    fn small_file_starts_fresh_and_removes_old_residue() {
        let dir = std::env::temp_dir().join(format!("tc-store-small2-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("a.bin.tcpart");
        let map = PathBuf::from(format!("{}.map", dest.to_string_lossy()));
        let entry = sample_entry(16);
        // 伪造上次失败留下的半成品与位图（内容故意写坏，证明不会被信任）
        fs::write(&dest, vec![9u8; 16]).unwrap();
        fs::write(
            &map,
            format!("{MAP_HEADER} {BLOCK_SIZE} 16 {}\n0\n", entry.blake3),
        )
        .unwrap();

        let p = PartFile::open(&dest, &entry).unwrap();
        assert_eq!(p.missing(), vec![0], "小文件必须整份重传");
        let stale = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".stale-"))
            .count();
        assert_eq!(stale, 0, "删除而不是隔离");
        // v0.22：单块小文件本来就不续传，现在连位图都不建——旧位图被精准删除后不再重建。
        assert!(!map.exists(), "单块小文件不应保留或重建位图");
    }

    /// v0.19 删除例外的防线：非半成品路径一律拒绝删除。
    #[test]
    fn remove_residue_refuses_non_artifact_paths() {
        let dir = std::env::temp_dir().join(format!("tc-store-guard-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let user_file = dir.join("重要资料.txt");
        fs::write(&user_file, b"keep me").unwrap();

        remove_residue(&user_file, "测试");
        assert!(user_file.exists(), "用户文件绝不能被这个入口删掉");
    }

    /// DONE 之后再次收到同名文件，必须完全重传，不能误续到旧进度。
    #[test]
    fn done_marker_forces_fresh_session() {
        let dir = std::env::temp_dir().join(format!("tc-store-done-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("a.bin.tcpart");
        let map = PathBuf::from(format!("{}.map", dest.to_string_lossy()));
        let size = BLOCK_SIZE as u64 * 2 + 10;
        let entry = sample_entry(size);
        {
            let mut p = PartFile::open(&dest, &entry).unwrap();
            p.write_block(0, &vec![7u8; BLOCK_SIZE]).unwrap();
            p.finalize(&dir.join("final.bin")).unwrap();
        }
        assert!(!map.exists(), "v0.17.1：成功后不应残留 .tcpart.map");
        // 数据文件已被 rename 走；同名再来一次时应按全新会话重建，不能读成已收 0 块
        let p = PartFile::open(&dest, &entry).unwrap();
        assert_eq!(p.missing().len(), 3);
    }

    /// v0.19：收尾后把源修改时间写回目标文件；路径不存在（SAF 伪标识）时安全跳过。
    #[test]
    fn apply_mtime_writes_source_time() {
        let dir = std::env::temp_dir().join(format!("tc-store-mtime-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("mtime.bin");
        fs::write(&p, b"x").unwrap();

        let mut store = PathStore;
        store.apply_mtime(&p, 1_600_000_123);
        let secs = fs::metadata(&p)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert_eq!(secs, 1_600_000_123);

        // 不存在的路径不能报错：安卓 SAF 交回来的可能是 URI 而不是真实路径
        store.apply_mtime(&dir.join("not-a-real-path"), 1_600_000_123);
    }

    #[test]
    fn unique_path_does_not_overwrite() {
        let dir = std::env::temp_dir().join(format!("tc-unique-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.txt");
        fs::write(&p, b"first").unwrap();
        let q = unique_path(&p);
        assert_ne!(p, q);
        assert!(q.to_string_lossy().contains("(1)"));
    }

    /// v0.12 强制重传：本次文件保留源文件名，旧文件按 (1) 改名让位，绝不覆盖。
    #[test]
    fn force_finalize_moves_old_file_aside_and_keeps_source_name() {
        let dir = std::env::temp_dir().join(format!("tc-aside-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let final_path = dir.join("a.txt");
        fs::write(&final_path, b"old content").unwrap();

        let entry = sample_entry(16);
        let part = dir.join("a.txt.tcpart");
        let mut p = PartFile::open(&part, &entry).unwrap();
        p.write_block(0, &[7u8; 16]).unwrap();
        p.finalize_aside(&final_path).unwrap();

        assert_eq!(
            fs::read(&final_path).unwrap(),
            vec![7u8; 16],
            "本次文件占源文件名"
        );
        assert_eq!(
            fs::read(dir.join("a (1).txt")).unwrap(),
            b"old content",
            "旧文件只改名，内容不变"
        );
    }

    /// v0.22：单块小文件懒创建——prepare 不碰磁盘；write_block 只建 .tcpart（无 .map）；
    /// 收尾改名后不留位图；内容与 mtime 都正确，且全程不产生 .map。
    #[test]
    fn single_block_prepare_is_lazy_and_skips_map() {
        let dir = std::env::temp_dir().join(format!("tc-store-lazy-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("tiny.jpg.tcpart");
        let map = PathBuf::from(format!("{}.map", dest.to_string_lossy()));
        let data = vec![0x33u8; 4096];
        let (blake3, block_hashes) = crate::hash::hash_reader(&data[..]).unwrap();
        let entry = FileEntry {
            id: "f0".into(),
            root_id: "r0".into(),
            rel_path: "tiny.jpg".into(),
            size: 4096,
            mtime: 1_600_000_123,
            mode: 0o644,
            blake3,
            block_hashes,
        };
        assert_eq!(entry.block_count(), 1, "样本应是单块文件");

        // prepare 阶段绝不落盘
        let mut p = PartFile::prepare(&dest, &entry).unwrap();
        assert!(!dest.exists(), "prepare 不应创建 .tcpart");
        assert!(!map.exists(), "prepare 不应创建 .map");

        // 写块后才出现 .tcpart，但永不出现 .map
        p.write_block(0, &data).unwrap();
        assert!(dest.exists(), "写块后应有 .tcpart");
        assert!(!map.exists(), "单块文件不应创建位图");

        p.verify(&entry).unwrap();
        let out = p.finalize(&dir.join("tiny.jpg")).unwrap();
        assert_eq!(fs::read(&out).unwrap(), data, "内容必须一致");
        assert!(!map.exists(), "成功后不应残留位图");

        let secs = fs::metadata(&out)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert_eq!(secs, 1_600_000_123, "mtime 应已写到落盘文件");
    }
    /// 0 字节文件没有块，prepare 阶段必须把空 .tcpart 建出来，否则 finalize 重开会 NotFound。
    #[test]
    fn empty_file_prepare_creates_part_and_finalizes() {
        let dir = std::env::temp_dir().join(format!("tc-store-empty-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let part = dir.join("empty.txt.tcpart");
        let entry = sample_entry(0);
        let mut p = PartFile::prepare(&part, &entry).unwrap();
        assert!(part.exists(), "0 字节文件必须在 prepare 阶段建出空 .tcpart");
        assert!(p.complete());
        p.close_handles();
        let saved = p.finalize(&dir.join("empty.txt")).unwrap();
        assert_eq!(fs::metadata(&saved).unwrap().len(), 0);
        assert!(!part.exists(), "成功后不应残留 .tcpart");
        let _ = fs::remove_dir_all(&dir);
    }

    /// 旧 .tcpart 比本次声明更长时，不续传必须截断；否则正式文件会带着旧尾巴交付。
    #[test]
    fn stale_longer_part_is_truncated_before_rewrite() {
        let dir = std::env::temp_dir().join(format!("tc-store-truncate-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let part = dir.join("a.bin.tcpart");
        let size = BLOCK_SIZE as u64 * 2;
        let entry = sample_entry(size);
        fs::write(&part, vec![0xAAu8; (size + 100) as usize]).unwrap();
        let mut p = PartFile::open(&part, &entry).unwrap();
        assert_eq!(
            fs::metadata(&part).unwrap().len(),
            0,
            "没有可续传位图时必须把旧半成品截断到 0"
        );
        p.write_block(0, &vec![7u8; BLOCK_SIZE]).unwrap();
        p.write_block(1, &vec![7u8; BLOCK_SIZE]).unwrap();
        p.verify(&entry).unwrap();
        p.close_handles();
        let saved = p.finalize(&dir.join("a.bin")).unwrap();
        assert_eq!(fs::metadata(&saved).unwrap().len(), size);
        let _ = fs::remove_dir_all(&dir);
    }
}
