---
name: tongchuan-tc
description: 用 tc 命令行操作「通传」局域网点对点文件传输工具时使用。覆盖发送/接收/守护进程/设备发现/信任管理/历史重传/诊断；当用户提到通传、tc send、tc recv、局域网传文件、手机传 NAS、tc daemon、tc discover、tc trust 等时使用。NAS 上跑的是飞牛应用（2026-12 部署版 1.8.0）；一律用部署版 /vol1/@appcenter/tongchuan/bin/tc，项目根的 1.0.0 旧二进制已隔离。
---

# tc —— 通传 CLI 操作

局域网内的目录互传工具：手机、电脑、NAS 直连互传整个目录，TLS 1.3 加密，不经云端中继。
本技能由通传项目自身维护，源文件在 `AI/tongchuan/src/skills/tongchuan-tc/SKILL.md`；
改完跑 `scripts/install-skill.sh` 同步到 `$DSH_HOME/skills/`。

## 本机约定（优先于下文示例）

- **用部署版，别用项目版**：
  ```bash
  TC=/vol1/@appcenter/tongchuan/bin/tc
  $TC version    # 1.8.0，正在跑
  ```
  项目根那个 `tc` 曾是 **1.0.0 旧版**（带已删除的 `clip` 子命令），2026-12-01 已移入 `AI/_隔离区/tongchuan-旧tc二进制_*`。找不到部署版时才考虑 `tc build --release` 现编，别去翻旧二进制。
- **守护进程已在跑**：`tc daemon --config /vol1/@appdata/tongchuan/config.toml`，监听 **28718**（传输+发现）与 **28719**（管理页）。改完配置要重启才生效。
- **应用数据目录**：`/vol1/@appdata/tongchuan/`（config.toml、identity/、logs/、queue/）属主 `tongchuan:tongchuan`、权限 600。本机当前用户（860517719）实测读得到；**别的用户/会话未必**，拿不准就用项目里那份可读副本：
  - 配置：`/vol1/1000/SSD/DSH/AI/tongchuan/config.toml`（内容与应用一致，项目版 tc 能解析它）
  - 身份：`/vol1/1000/SSD/DSH/AI/tongchuan/identity/` —— **这是项目副本，指纹与应用实际身份不同**。
    要管应用那张信任表，必须显式指 `--identity /vol1/@appdata/tongchuan/identity`（属主 tongchuan，当前用户读不到时需提权），
    否则 `tc trust approve` 批的是一台不存在的设备。
- **管理页**：`http://127.0.0.1:28719/`，`/api/health` 匿名可探活（返回 `ok`）。
- 输出默认 key=value；`--json` 输出 JSON。`--help` 看帮助，`--help-json` 拿完整命令 schema。

## 命令分组（1.8.x）

| 组 | 命令 | 干什么 |
| --- | --- | --- |
| 传输 | `send` `dests` `resend` `queue` `flush` | 发送、列对端落点、历史重传、看队列、补发 |
| 接收 | `recv` `daemon` | 起接收端、起守护进程 |
| 设备与信任 | `identity` `discover` `trust` | 本机身份、发现设备、信任表管理 |
| 诊断 | `version` `history` `diag` | 版本、发送历史、诊断导出 |
| 更新 | `update check` `update download` | 查 GitHub 最新版本、下载本平台安装包（带 SHA-256 校验） |

## 常用流程

### 发文件到 NAS（手机/电脑 → NAS）

```bash
TC=/vol1/@appcenter/tongchuan/bin/tc
# 1) 发现在线设备（默认 3 秒）
$TC discover --timeout 5
# DISCOVER count=N  →  PEER addr=IP:PORT fp=指纹 name=别名 platform=linux/android
# 2) 发送（--dir 可重复，一次发多个目录）
$TC send --to <IP>:28718 --dir <目录> [--dir <目录2>] [--dest-id <落点>]
```

- 对端证书指纹已知时直接 `--peer-fp <HEX>` 跳过发现。**没给 --peer-fp 时会用发现到的指纹做 TOFU 固定，并打印「固定了哪台设备、指纹前 16 位」——看清名字再继续。**
- 对端有多个落点（destinations）时用 `--dest-id` 指定。
- 默认增量：内容相同跳过，不同自动让位为 `名字 (1).扩展名`。
- 失败自动入队，之后 `tc flush --dir <队列目录>` 补发；`--retry` 失败按 30s/2m/10m 自动补发。

### NAS 收文件（对外提供接收）

守护进程已在跑（`tc daemon`），NAS 侧一般不用 `recv`。手机装通传 App 后自动发现。信任模式 `closed`（默认）下陌生设备要人工批准：

```bash
# 管「应用那张信任表」必须指应用身份目录，否则批的是项目副本那台不存在的设备
ID=/vol1/@appdata/tongchuan/identity
$TC trust list --identity $ID        # 已批准
$TC trust pending --identity $ID     # 待批准列表（陌生设备来过就会出现在这里）
$TC trust approve <FP> --alias 手机 --identity $ID
$TC trust revoke <FP> --identity $ID / $TC trust rename <FP> --alias 新名字 --identity $ID ...
```

### 看状态

```bash
# 发送历史是 send-history.jsonl，落在 CLI 默认目录（不在应用数据 logs/ 里）
$TC history --limit 20
$TC history --history-dir ~/.local/share/tongchuan/history --limit 20
$TC queue --dir /vol1/@appdata/tongchuan/queue                      # 离线队列
$TC identity --dir /vol1/1000/SSD/DSH/AI/tongchuan/identity         # 本机指纹
$TC diag --config /vol1/1000/SSD/DSH/AI/tongchuan/config.toml --out <目录>  # 诊断导出
```

注意两个「历史」不是一回事：`tc history` 读的是**发送历史** `send-history.jsonl`（默认 `~/.local/share/tongchuan/history/`）；
应用数据 `logs/history.jsonl` 是**接收历史**，用管理页或 `tc diag` 看。给 `--history-dir` 指错目录只会得到 `HISTORY count=0`。

### 起接收端（NAS 临时当接收器时用）

```bash
$TC recv --listen 0.0.0.0:28718 --dest <落点目录> --identity <身份目录> --trust-mode closed
```

### 检查/下载软件更新（1.7.0 起，部署版 1.8.0 已含）

```bash
$TC update check                 # UPDATE_CHECK current=1.8.0 latest=<最新> available=false ...
$TC update check --json          # AI 直接消费；含 notes/page/mirror/asset/sha256
$TC update download --dest /tmp/tc-update --json   # 有新版才下；无新版退出码 1 并说明
```

- 只查公开仓 `IVAI8605/tongchuan` 的 latest；`--api <url>` 可指向自建镜像或本地假响应（测试用）。
- 安装包的校验值取 Release 资产自带的 `sha256`，下载后必校验；没有校验值就不自动下载。
- 安卓/Windows 的安装动作由各端自己做（安卓系统安装器、Windows NSIS 静默安装），CLI 只到「下载并校验」为止。
- 部署版 1.8.0 已带 `update` 子命令（`--help-json` 里可见）。

## 退出码与输出（2026-12-01 实测）

- 成功 → **0**（`discover` 没发现设备也返回 0 并打 `DISCOVER count=0`，**空结果不是错误**）。
- **用法错误 → 2**：未知命令、缺必填参数（如 `tc send` 没给 `--to`、`tc identity` 没给 `--dir`）都是 **2**。
- **运行期错误 → 1**：如 `daemon --verify` 遇到端口被占，打 `ERROR: Address already in use` 并退出 **1**（守护进程在跑时这是预期，不是故障）。
- **对端永久拒绝 → 3**：未信任设备（untrusted）、并发已满/BUSY、版本或块大小不兼容都会退 **3**。
  脚本据此判「别重试」；网络抖动类失败仍是 **1**。
- 网络/握手失败按错误文案处理。

## 坑

- **一律用部署版** `/vol1/@appcenter/tongchuan/bin/tc`；项目根 1.0.0 旧二进制已隔离（命令集不同、`clip` 已删）。
- 应用数据目录 600 权限，别的用户读不了（本机当前用户实测可以）；读不到就换项目副本目录或管理页。
- `tc send` 的 `--to` 是**对端**的 28718；NAS 自己收发走 28718/28719，别发给自己（除非测试）。
- 旧版发现端口 53318 仍兼容（1.5.1 起双端口播发），同网段未升级设备仍能被发现。
- 配置里 `destination`/`allow` 决定落点与白名单，`browse_roots` 决定管理页「浏览…」能翻哪些盘——改配置前先备份。
- 断点续传按块记录，每文件 BLAKE3 校验；同名冲突自动让位，别指望覆盖。
- **1.6.3 起哈希缓存默认关**：`hash_cache=true` 会在「大小不变 + mtime 秒级不变」时判为已存在而跳过，属静默漏传；别随手打开。
