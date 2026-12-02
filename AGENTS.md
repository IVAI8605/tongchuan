# AGENTS.md — 通传

本文件是本项目的规范与约定唯一维护位置，不引用仓库外的文件；条目随项目需要直接补充在下方。

**规范是上位约束**：本项目不得违背。确需偏离的，必须先询问用户、以用户回复为准，并登记在 `项目状态卡.md` 第 2 节；未登记的偏离算违规。

---

## 项目补充

（本项目特有的条目。只写规范没覆盖、或本项目需要具体化的内容；与规范冲突的不在此处自行豁免。）

### 版本与构建节奏

- **不按「每次改动」升版**：单端改动（例如只改 Android 界面、只改管理页文案）只在需要交付该端时构建该端，不强制重编另外两端、也不为了统一版本号而升版。
- **只有这些情况才三端同步升级**：传输协议或共用行为变化、版本门禁会拦下旧端、或用户明确要求三端一致。
- 三端各自的当前版本与协议兼容范围，维护在 `项目状态卡.md` 的「三端版本支持表」；升版时只改那一处，不再散落在各处说明里。
- 发版产物默认只留本地，**用户点名才上传**。产物归档统一放 `/vol1/1000/SSD/DSH/AI/_外置/产物/tongchuan/release-v<版本>/`（Windows 经 T: 盘同路径访问）；项目目录下不再保留 `_外置/产物`。
- `dist/` 是发版工作目录，只留当次与上一版两代；更早的版本移入上面的归档目录，附 `SHA256SUMS.txt`。

### Windows 常驻启动（零可见窗口）

**现行做法（v0.21 起）：Tauri 桌面壳 `windows-gui/` 负责，不再用 VBS。**
壳进程以 `CREATE_NO_WINDOW` 拉起 sidecar `bin\tc.exe daemon`，并把 daemon 绑进
Job Object（`KILL_ON_JOB_CLOSE`），壳退出时 daemon 一并结束，不留孤儿。

- 启动入口：桌面/开始菜单快捷方式、安装器装完启动，都指向 `tongchuan-desktop.exe`。
- 历史说明：`scripts/windows/start-hidden.vbs` 已在提交 `0512770` 删除，
  `send-hidden.vbs` 更早就删了。**如果你的记忆或旧文档还提到这两个文件，那是过期信息。**
- 仍然成立的经验：不要用 `powershell.exe -WindowStyle Hidden` 拉常驻进程——
  powershell 是控制台程序，会先建控制台窗口再隐藏，屏幕上仍闪一下（2026-11-15 实测）。
  若将来确实需要 VBS 方案，必须 `WshShell.Run cmd, 0, False` 且文件存成 UTF-16LE 带 BOM
  （VBScript 按 ANSI 读会弄乱中文路径）——但当前代码路径不涉及。
- 自动化会话里必须常驻时（会话结束会回收子进程），用一次性计划任务执行启动命令，跑完把任务删掉。

### 构建缓存位置（2026-12-01 定）

**构建缓存一律不放 /vol1（SSD 系统分区），统一落 `/vol5/1000/10.8T-5/_devcache/tongchuan/`。**

```bash
export DEV_CACHE=/vol5/1000/10.8T-5/_devcache/tongchuan
export TMPDIR=$DEV_CACHE/tmp
export CARGO_TARGET_DIR=$DEV_CACHE/cargo-verify-target   # 或 cargo-android-target
```

- `scripts/gate.sh` 已默认读 `$DEV_CACHE`（目录不存在时退回项目内 `cache/tmp`，保证换机器还能跑）。
- `.cargo/config.toml` 的 `target-dir` 只是「没设环境变量」时的兜底，本机请用上面的 `CARGO_TARGET_DIR`。
- 教训：2026-12-01 一次任务里 `cache/` 涨到 44G、系统盘 `/tmp` 涨到 626M，都是构建/测试残留。
  测试临时目录要落在 `$TMPDIR`（已在 /vol5），不要用 `/tmp`。
- 清理一律移入 `AI/_隔离区/tongchuan<主题>_<时间>/`，不 `rm`。

### 文档入口

- 当前状态与待办看 `项目状态卡.md`（本地工作状态，不入库）。
- 现行文档只看 `docs/README.md`；旧版规划、实测报告和归档已移到项目外隔离区（`cache/DSH/20261117-通传精简/旧文档/docs-old/`），需要追溯再翻。

### 技能文件（由本项目维护）

- `skills/tongchuan-tc/SKILL.md` 是本项目维护的 DSH 技能（`tongchuan-tc`），随版本更新。
- 改完跑 `bash scripts/install-skill.sh` 同步到 `$DSH_HOME/skills/tongchuan-tc/`；脚本会先备份旧版再覆盖。
- 技能里的「部署版路径 / 端口 / 退出码 / 版本号」以实测为准，升级版本时一并更新。

### Linux 包构建

- 一律在 Linux 服务器本机原生编译，不做 Windows 交叉编译（本机没有 zig / musl-gcc / cargo-zigbuild，交叉编译也从未验证过）。
- 每次把当前工作区源码拷到服务器上一个干净的构建副本（例：`~/tongchuan-build-<日期>`），编译前逐文件核对哈希与仓库一致。**不要覆盖服务器上已有的旧快照/运行目录**，也不要往运行目录写构建产物。
- 命令：`CARGO_TARGET_DIR=<构建目录>/target ~/.cargo/bin/cargo build --release -p tongchuan`。非交互式 ssh 不加载登录 PATH，必须写 `~/.cargo/bin/cargo` 完整路径。
- `Cargo.toml` 的 `[profile.release] strip = true` 与 `.cargo/config.toml` 里的 `--remap-path-prefix` 必须成对保留：只 strip 不重映射，panic 里的源码绝对路径仍留在 `.rodata`。实际配置文件不入库，模板见 `.cargo/config.example.toml`。
- Windows zip / setup / APK / Linux 四个包尽量来自同一次同源构建，避免同版本出现两套不同产物。
- **fpk 签名（2026-12-02 加固）**：`fpk/build-fpk.py` 出包后会自动补签名（调共享签名器 `AI/_tool/bin/fnpack-sign`，本质是让 `fnpack build` 用已导入的开发者证书重新打包签名）：
  - 已 `fnpack cert import` 证书且 `fnpack` 在 PATH → 自动把 `dist/tongchuan-<版本>-linux-x64.fpk` 替换为**签名包**，并刷新同名 `.sha256`
  - 没证书 / 没 fnpack（如 Windows 无证书环境）→ 打 WARN 保留未签名包，构建不中断
  - 工具和证书都在但签坏 → **报错中止**，绝不静默把未签名包当正式包
  - `TC_NOSIGN=1` 可强制跳过签名（纯本地调试）
  - 私钥只在开发机 `fnpack cert import` 处，不在仓库；证书只能从飞牛官方开发者平台申请
- **fpk 自检（2026-12-02 加）**：出包与签名后各跑一次共享自检器 `AI/_tool/bin/fpk-verify`（未签名件加 `--allow-unsigned` 只查结构，签名件全量查 `checksums.json` 逐文件 SHA-256 + 证书 DER 指纹），不通过即中止。打包硬约束（详见 `AI/_tool/docs/2026-12-02_飞牛FPK签名自检与上架要点.md`）：manifest 行尾必须 LF、`desktop_applaunchname` ≤32 字符且与 `ui/config` 的 `.url` 键一致、`appname` 升级时一个字符都不能动、**签名后不要再动包**（补权限/转行尾都要挪到打包前）
- **平台规则（2026-12-02 官方更新）**：manifest 当前合规（`platform=x86`、`os_min_version=1.2.1200`、单端口 `service_port=28719`、`run-as=package`）；若以后用向导变量/多端口需 `os_min_version>=1.2.1200`；文件接口须按真实 `/vol*` + 授权目录 + 卷边界校验、读/写/删分别校验；**勿用 `st_dev+inode` 长期识别文件**（用文件系统 UUID）；可选 `feature.app` 配 App WebUI 容器（App≥1.36.0）。规则速查 `AI/_tool/docs/2026-12-02_飞牛开放平台更新解读与上架规则.md`，官方原文 `AI/_tool/docs/fnos-platform/llms-full.txt`（`fnos-docs-sync` 刷新）
