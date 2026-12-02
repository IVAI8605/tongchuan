# 通传 · NAS fpk 包（飞牛 fnOS 应用）

把通传打包成飞牛 OS（fnOS）可安装的 `.fpk`，由应用中心管理（安装 / 启停 / 升级 / 卸载），取代「手工 systemd + 裸二进制」的部署方式。

## 版本

- fpk 版本取自根 `Cargo.toml` 的 `workspace.package.version`（与三端统一；当前 `1.8.0`），可用环境变量 `TC_FPK_VERSION` 覆盖。
- 内含的 `tc` 二进制取自当前源码的 release 构建。

## 构建

```bash
# 1) 先出 tc 二进制（release）
CARGO_TARGET_DIR=<项目外纯ASCII目录>/tongchuan-target cargo build --release -p tongchuan
# 2) 再打 fpk（纯 Python 标准库，无外部依赖）
python3 fpk/build-fpk.py
```

产物：`dist/tongchuan-<版本>-linux-x64.fpk` 与同名 `.sha256`。

## 签名（开发者证书）

开发者证书导入 `fnpack`（`fnpack cert import -key ./developer.key -crt ./developer.crt`）后，上面的 `python3 fpk/build-fpk.py` 会自动把产物替换为**签名包**（包内多出 `META-INF/{checksums.json,developer.crt,signature.json}`），并刷新同名 `.sha256`。

- 没证书 / 没 fnpack：打 WARN 出未签名包（本地调试用），构建不中断。
- 有证书但签名失败：报错中止，不会产出「看似正式实则未签名」的包。
- 纯本地调试想跳过签名：`TC_NOSIGN=1 python3 fpk/build-fpk.py`。
- 签名只解决「上架 / 信任」；本机命令行安装签名包仍会打印 `Accepting package signature risk for local application`，且仍需先卸载再装（2026-12-02 实测，签名不改变本机通道行为）。

## 安装 / 上架

- **手动安装（网页）**：飞牛「应用中心 → 手动安装」上传 fpk；无签名的第三方 fpk 需在网页版 App Center 勾选「签名风险」确认后才能装（手机端 App 点确认会失败）。
- **命令行安装（本机 root，可自动化）**：本机 `appcenter-cli install-fpk` 走「本地应用」通道，会打印 `Accepting package signature risk for local application [x].` 后安装未签名包。前提：App Center 的「手动安装」开关开着；**已装状态必须先卸载**；通传 1.5.1 实测卸载会删 `/vol1/@appdata/tongchuan`（是否删除因应用而异），**必须先备份**、需要时装完恢复。用共享脚本一条龙（备份→卸载→恢复→安装→启动→验证）：`AI/_tool/bin/fnos-fpk-install -n <fpk>` 预演、加 `-y` 执行（提权通道自动选：本机 docker 可用 + appcenter-cli 免密，可零密码；DSH 会话 NoNewPrivs=1 时用 `danger-full-access` 运行）。
  **必须带 `-e <向导env文件>`**：`wizard/install` 里 `wizard_port` 是 `required`，网页安装有向导界面填，CLI 没界面，不传会报 `wizard required field wizard_port not found`（错误码 19000，脚本显示成 `Something wrong with environment variables.`）导致装不上。模板见 [`wizard/install.env.example`](wizard/install.env.example)：
  ```bash
  cp fpk/wizard/install.env.example /tmp/tc-wizard.env   # 按需改端口/模式
  AI/_tool/bin/fnos-fpk-install -y -e /tmp/tc-wizard.env "$PWD/dist/tongchuan-1.7.0-linux-x64.fpk"
  ```
  详见 [飞牛 CLI 安装未签名 FPK 实测](../docs/2026-11-30_飞牛CLI安装未签名FPK实测.md) 与 [飞牛 FPK 自动化安装最终结论](../docs/2026-12-01_飞牛FPK自动化安装最终结论.md)。
- **上架应用中心**：提交同一份 fpk；包内不写死任何私有卷路径，默认接收落点在共享文件夹 `tongchuan` 下，符合通用分发。

## 默认行为

- 首次 `start` 在应用数据目录生成可编辑的 `config.toml`（端口、接收落点都在里面）。
- **接收落点**：落在应用的**共享文件夹「tongchuan」**下（系统创建、文件管理器可见、并 ACL 授权给应用用户）。**首次安装可命名子目录**（默认「通传接收」）。之后也能改 `config.toml` 的 `destination` 并同步 `allow`，再 `cmd/main restart`。
- **运行身份**：以专用包用户运行（`run-as: package`），不申请 root、不使用 Docker。
- **权限最小化**：`config/resource` 只声明共享文件夹 `tongchuan`；只监听传输 `28718` 与管理页 `28719` 两个主端口，另监听旧版发现端口 `53318` 仅用于兼容未升级设备；接收文件只写共享文件夹下的落点，配置/日志/身份只写应用数据目录；不读其他应用数据、不扫描 NAS 其他目录、文件不经过云端。manifest 描述与安装向导第一步都有同一份权限说明。
- **管理页**：`http://<NAS>:28719/`，**首次打开设置管理密码，之后密码登录**（`/api/health` 匿名）。
- **安全默认开启**（`trust_mode=closed`）：陌生设备首次发送需在管理页生成二维码配对或手动批准，**不免鉴权**（上架要求）。安装向导可选「宽松模式」（`open`，同网段发现即传，仅自用）。
- **卸载与数据**：`uninstall_callback` 本身只提示数据位置、不删数据；但**实测 `appcenter-cli uninstall` 会把 `/vol1/@appdata/tongchuan` 整个删掉**（身份/信任/队列都在里面），所以命令行重装必须先备份、装完恢复（`fnos-fpk-install` 已内置）；`@appshare/tongchuan` 里的接收文件不跟着删。

## 包结构（照 fnOS fpk 规范）

```
fpk = gzip(tar)
├── manifest            appname/version/display_name/desc/service_port/checksum(=app.tgz 的 md5)
├── app.tgz             bin/tc + ui/config + ui/images/icon_*.png
├── cmd/*               install_init / install_callback / main / uninstall_* / upgrade_*（带可执行位）
├── config/privilege    run-as
├── config/resource     data-share 声明
├── ICON.PNG / ICON_256.PNG
└── ui/                 ui/config（桌面入口指向 28719）+ ui/images
```

生命周期脚本 `cmd/main {start|stop|status|restart}`：首次 start 生成 `config.toml` 并用 `bin/tc daemon --config` 拉起；PID、日志、identity、queue、received 全在应用数据目录。

## 迁移（从手工部署切到 fpk）

1. **端口冲突**：先停掉现有手工 `tc daemon`（占着 28718/28719），否则 fpk 启动会因端口占用失败。
2. **沿用旧身份**：把旧 `identity/`（含 `identity.key`/`identity.cer`/`trust.jsonl`）放到 `应用数据目录/.identity-import/`，首次启动会自动导入并把该目录改名留档，延续原 NAS 指纹、无需重新配对。私钥不进包。
3. **接收落点**：默认共享文件夹 `tongchuan` 下的 `通传接收`，按需在安装向导或 `config.toml` 改。

## 与源码的关系

`fpk/` 只放打包脚本与生命周期模板，不改 Rust 源码；`build-fpk.py` 负责组装 fpk。

