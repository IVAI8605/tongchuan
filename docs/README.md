# 通传 · 开发速查

> 日常开发与构建看这份；产品介绍见根目录 [README](../README.md)，逐版本改动见 [CHANGELOG](../CHANGELOG.md)。
> 旧的规划、实测报告与历史说明已移到项目外隔离区（`cache/DSH/20261117-通传精简/旧文档/docs-old/`），需要追溯再翻。

## 版本与协议

- 版本号唯一来源：根 `Cargo.toml` 的 `workspace.package.version`（当前工作区 `1.8.3`，已发布产物仍是 `1.8.0`；三端同号发，Windows / Android / fpk 都按这个唯一来源出包；协议仍 `0.20`）。
- 传输协议固定在 `crates/tc-core/src/session.rs` 的 `0.20`，与包版本解耦；门禁只比主次版本，`0.20.x` 各端互通。

## 巡检记录

- [bug 类型归类与门禁映射（2026-12-03 七轮巡检）](2026-12-03_bug类型归类与门禁映射.md)：高危/中危按根因归为 5 大类，逐类标出门禁落实情况；本次新增 F–M 八类静态检查。


- [低危问题台账（2026-12-03 全项目巡检）](2026-12-03_低危问题台账.md)：七轮巡检的低危问题统一留档，按需处理。

## 运维记录

- [飞牛 CLI 安装未签名 FPK 实测（1.5.1）](2026-11-30_飞牛CLI安装未签名FPK实测.md)（2026-12-01 已更正：失败仅限 `trim-cli` 远程通道，本机 `appcenter-cli` 流程可用）
- [飞牛 FPK 自动化安装最终结论（给 DSH）](2026-12-01_飞牛FPK自动化安装最终结论.md)

## 目录

| 路径 | 用途 |
|---|---|
| `crates/tc-core` | 传输协议、会话、TLS、续传、信任库、历史、管理页 |
| `crates/tc-jni` | Android JNI 门面 |
| `android/` | Android 客户端（Kotlin/Java + Compose，包名 `com.tongchuan`） |
| `windows-gui/` | Windows 桌面端（Tauri 2：原生托盘 + 管理页窗口 + NSIS 安装包） |
| `fpk/` | 飞牛 fnOS 应用包打包脚本 |
| `configs/` | 配置模板与 systemd unit 模板 |
| `tests/` | 集成测试（端到端、并发、信任门禁） |

运行数据在项目根的 `identity/`、`logs/`、`queue/`、`received/`（含设备私钥），不入库；`identity.key` / `identity.cer` 另在 `.gitignore` 按文件名兜底。

## 软件内更新（1.7.0）

- 检查/下载：`tc update check [--json]`、`tc update download --dest DIR [--json]`；GitHub 为主源，123 网盘备用入口由 Release 正文里的分享链接提供。
- 安卓在设置页「软件更新」，Windows 在托盘「检查更新…」；两端启动后都会静默检查一次。
- 改发布流程时注意：资产按后缀匹配（`*.apk` / `*setup.exe` / `*.fpk`），校验值取 Release 资产的 `digest`，别写死文件名。

## 常用命令

```bash
# NAS 上先加载工具 PATH（source 后 $AI_TOOL / adb / gradle / NDK 可用）
source "$AI_TOOL/env.sh"

cargo test --workspace                 # 全部测试
cargo build --release -p tongchuan     # 出 tc（Windows 为 tc.exe）
pwsh -NoProfile -File scripts/verify.ps1   # 门禁：构建→测试→回环→管理页冒烟→产物/版本校验
```

> `target-dir` 要指向项目外的纯 ASCII 目录（中文路径会让 `ring` 链接失败）；别用系统盘 `/tmp`。

## 质量门禁补充（2026-12-01）

- `scripts/gate.sh` 第 4 类新增 **4d：回归类型静态检查**（`scripts/check-regression-types.sh`，带反例/正例自测）：
  只读句柄做需要写权限的调用（Windows 会 `ERROR_ACCESS_DENIED`）、测试数据里 TOML 双引号包 Windows 路径、
  域名解析只取第一条地址。
- 第 5 类改为 `scripts/check-private-keys.sh`：按索引 blob 同时查 PEM 与 DER（PKCS#8 / SEC1，
  覆盖 Ed25519/RSA/EC 的算法 OID），带 `--self-test`；`.gitignore` 已按文件名兜底 `identity.key` / `identity.cer`。
- 更新下载并发：`tc-core/src/update.rs` 用进程内单槽 `try_lock`，第二个下载直接拒绝，并有并发用例；
  跨进程（桌面壳 sidecar 与手动 CLI）仍可能并跑，靠桌面单实例规避。
- 身份文件绝不入库；历史上曾误提交，已于 2026-12-01 重写历史并强推，泄漏身份已轮换。

## Android 构建

1. 交叉编译 Rust 内核为 `libtc_jni.so`，拷进 `android/app/src/main/jniLibs/arm64-v8a/`（`.so` 不入库，干净 clone 后必做）：

```bash
NDK_BIN="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin"
CC_aarch64_linux_android="$NDK_BIN/aarch64-linux-android24-clang" \
CXX_aarch64_linux_android="$NDK_BIN/aarch64-linux-android24-clang++" \
AR_aarch64_linux_android="$NDK_BIN/llvm-ar" \
CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$NDK_BIN/aarch64-linux-android24-clang" \
CARGO_TARGET_DIR=<项目外纯ASCII目录>/tongchuan-android-target \
cargo build --release -p tc-jni --target aarch64-linux-android
cp <...>/aarch64-linux-android/release/libtc_jni.so android/app/src/main/jniLibs/arm64-v8a/
```

2. Gradle 打包（用项目内可写缓存；只用 `arm64-v8a`）：

```bash
cd android
GRADLE_USER_HOME=$PWD/cache/gradle-home gradle --no-daemon :app:assembleRelease :app:testDebugUnitTest
```

**签名**：release 默认走正式密钥——构建时用环境变量 `TC_KEYSTORE_PROPS` 指向一份 `keystore.properties`（含 `storeFile/storePassword/keyAlias/keyPassword`）即启用；未设置则退回 debug（开发包）。密钥与密码放在仓库外受保护目录（如项目根 `_keys/android/`），不入库。

**Windows 本机出包（2026-12-01 实测）**：工具链齐全时可直接构建，不需要安卓构建机。

- `scripts/android/build-apk.ps1` 会先跑跨项目规范检查；只想验证功能时可单独跑 `scripts/android/build-android.ps1`（只出 `.so`），再用 Gradle 打包。
- 项目在 SMB 网络盘上时 Gradle 做不了增量状态跟踪（`packageDebugResources` 会报无法计算 MD5），
  把 `android/` 复制到本地盘再构建：排除 `build/`、`cache/`，并在复制目录的上一级放一份 `Cargo.toml` 供版本号读取。
- `android/local.properties` 的 Windows 路径必须用正斜杠（`sdk.dir=D:/.../Sdk`）：Java Properties 会吞掉反斜杠转义，
  写成 `D:\...` 会被 AGP 判成「文件名、目录名或卷标语法不正确」。

## Windows 构建

在 Windows 构建机（需 Rust + Node + WebView2）：

```powershell
# 一条命令：出 tc.exe -> 自动拷进 src-tauri\bin\ 并校验版本 -> 出 NSIS 安装包
pwsh -NoProfile -File scripts\build-desktop.ps1
```

## NAS 飞牛 fpk

```bash
python3 fpk/build-fpk.py      # 产物：dist/tongchuan-<版本>-linux-x64.fpk（版本读 Cargo）
```

## 本机运行与测试（端口 / 防火墙）

- 端口：UDP `28718` 发现（同时兼容旧 `53318`）、TCP `28718` 传输、TCP `28719` 管理页。
- 测试进程默认只绑回环：`crates/tc-core/src/discover.rs` 的 `bind_ip()` 在 cargo 测试可执行文件
  （`target/*/deps` 下带哈希名）或设了 `TC_BIND_LOOPBACK=1` 时绑 `127.0.0.1`，正式二进制仍绑 `0.0.0.0`。
  这样每次重建都不会被 Windows 防火墙当成「新程序」再弹一次授权框。
- 需要放行时不要按程序放行（deps 下文件名带哈希，重建即失效），用按端口规则：

```powershell
pwsh -NoProfile -File scripts\windows-firewall.ps1 -Status          # 看现状（默认）
pwsh -NoProfile -File scripts\windows-firewall.ps1 -Apply           # 需管理员：建 4 条按端口规则
pwsh -NoProfile -File scripts\windows-firewall.ps1 -Remove          # 需管理员：撤销
pwsh -NoProfile -File scripts\windows-firewall.ps1 -CleanTestRules  # 需管理员：清 tc_core-<hash> 残留
```

  规则名：`通传 发现 UDP 28718`、`通传 发现 UDP 53318`、`通传 传输 TCP 28718`、`通传 管理 TCP 28719`，
  组 `通传（按端口）`，仅 Private、仅本子网；也可直接 `Remove-NetFirewallRule -Group '通传（按端口）'` 撤销。
  脚本不会自己弹 UAC，需在管理员 PowerShell 里运行。
- 已有的 `通传 入站` / `通传 入站（公用，限本地子网）` 是按正式安装程序的规则，保留不动；
  按端口规则只为开发版与测试覆盖同样的端口。

## 约定

- push / GitHub Release 需用户明确授权。
- 清理只移不删，移动前留清单；不写 `identity/identity.key`、`config.toml`、`.cargo/config.toml` 与运行时数据。
- 构建产物放项目外；仓库只保留源码、脚本、模板与文档。
