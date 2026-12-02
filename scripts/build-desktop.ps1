# 通传 Windows 桌面壳一键构建：出 tc.exe -> 自动放进 Tauri resources -> 校验版本 -> 出 NSIS 安装包。
# 取代 docs/README 里手工 copy 的步骤，避免 tc.exe 与 Cargo.toml 版本漂移。
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$manifest = Join-Path $root 'Cargo.toml'
$tauriDir = Join-Path $root 'windows-gui/src-tauri'
$binDir = Join-Path $tauriDir 'bin'
$tcExe = Join-Path $binDir 'tc.exe'

# 版本唯一来源：根 Cargo.toml 的 workspace.package.version
$verLine = Select-String -Path $manifest -Pattern '^version = "([^"]+)"' | Select-Object -First 1
if (-not $verLine) { throw "Cargo.toml 里找不到 version" }
$ver = $verLine.Matches[0].Groups[1].Value

# 1) 出 tc.exe
# 产物目录必须与 .cargo/config.toml 的 target-dir 一致，否则脚本找不到 tc.exe 直接抛错。
# config.toml 把 target-dir 指向 AI/_tool/build/tongchuan-target（项目目录含中文，
# ring 的 ar 处理不了，所以不能落在项目内 target/）。环境变量 CARGO_TARGET_DIR 优先。
$buildRoot = Split-Path -Parent (Split-Path -Parent $root)
$targetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path (Join-Path $buildRoot '_tool') 'build/tongchuan-target' }
$targetDir = [System.IO.Path]::GetFullPath($targetDir)
$env:CARGO_TARGET_DIR = $targetDir

$cargo = (Get-Command cargo -ErrorAction SilentlyContinue).Source
if (-not $cargo) { $cargo = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe' }
Push-Location $root
try {
    & $cargo build --release -p tongchuan
    if ($LASTEXITCODE -ne 0) { throw "cargo build 失败（exit=$LASTEXITCODE）" }
} finally { Pop-Location }
$built = Join-Path $targetDir 'release/tc.exe'
if (-not (Test-Path $built)) {
    throw "找不到构建产物 $built（target-dir=$targetDir，请核对 .cargo/config.toml 与 CARGO_TARGET_DIR）"
}

# 2) 自动 copy 到 Tauri resources 并校验版本（只覆盖 tc.exe，不删别的）
New-Item -ItemType Directory -Force -Path $binDir | Out-Null
Copy-Item -Force $built $tcExe
$got = (& $tcExe version | Out-String).Trim()
if ($got -ne $ver) { throw "tc.exe 版本 $got 与 Cargo.toml $ver 不一致" }
Write-Output ("TC_EXE PASS version=" + $got)

# 3) 桌面壳自己的两处版本也要跟 Cargo 一致（精确比较，不能用子串——
#    1.8.2 会命中 1.8.20 / 依赖版本号，版本漂移照样放打包过）。
$conf = Get-Content (Join-Path $tauriDir 'tauri.conf.json') -Raw | ConvertFrom-Json
if ([string]$conf.version -ne $ver) { throw "tauri.conf.json 版本 $($conf.version) 与 Cargo.toml $ver 不一致" }
$ct = Get-Content (Join-Path $tauriDir 'Cargo.toml') -Raw
if ($ct -notmatch "(?m)^version\s*=\s*`"$ver`"$") { throw "windows-gui Cargo.toml 版本与 Cargo.toml $ver 不一致" }

# 4) 出 NSIS 安装包
# tauri build 会自己调 `cargo metadata`，但 npx 起的子进程不一定继承到 cargo 的 PATH
# （实测报 program not found）。这里显式把 cargo 所在目录塞进 PATH。
$cargoDir = Split-Path -Parent $cargo
if ($cargoDir -and ($env:PATH -notlike "*$cargoDir*")) {
    $env:PATH = "$cargoDir;$env:PATH"
}
# tauri 用的是 npx.cmd；PowerShell 里直接写 npx 在部分 ExecutionPolicy 下会被拦
$npx = (Get-Command npx.cmd -ErrorAction SilentlyContinue).Source
if (-not $npx) { $npx = (Get-Command npx -ErrorAction SilentlyContinue).Source }
if (-not $npx) { throw "找不到 npx（需要 Node.js）" }
Push-Location $tauriDir
try {
    & $npx '@tauri-apps/cli@2.13.0' build
    if ($LASTEXITCODE -ne 0) { throw "tauri build 失败（exit=$LASTEXITCODE）" }
} finally { Pop-Location }
Write-Output "DESKTOP PASS"
