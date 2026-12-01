# 通传 Windows 防火墙维护：用「按端口 + 专用网络 + 本子网」的规则替代逐程序放行。
#
# 为什么按端口而不是按程序：cargo 的测试可执行文件在 target\...\deps 下带哈希文件名，
# 每重建一次就是一个「新程序」，防火墙会重新弹一次授权框，并在系统里堆一条
# tc_core-<hash> 规则。测试与开发版不需要区分程序，按端口放行一次即可长期有效。
#
# 用法（需要管理员权限的 PowerShell；脚本不会自己弹 UAC，也不改系统别的规则）：
#   pwsh -NoProfile -File scripts\windows-firewall.ps1 -Status          # 只看现状（默认）
#   pwsh -NoProfile -File scripts\windows-firewall.ps1 -Apply           # 建/刷新按端口规则
#   pwsh -NoProfile -File scripts\windows-firewall.ps1 -Remove          # 撤销本脚本建的规则
#   pwsh -NoProfile -File scripts\windows-firewall.ps1 -CleanTestRules  # 清理 tc_core-<hash> 残留
param(
    [switch]$Status,
    [switch]$Apply,
    [switch]$Remove,
    [switch]$CleanTestRules
)

$ErrorActionPreference = 'Stop'

# 规则名固定且集中定义：文档、撤销命令都按这里的名字来，改名要同步 docs/README.md。
$group = '通传（按端口）'
$rules = @(
    @{ Name = '通传 发现 UDP 28718'; Protocol = 'UDP'; Port = 28718 },
    @{ Name = '通传 发现 UDP 53318'; Protocol = 'UDP'; Port = 53318 },
    @{ Name = '通传 传输 TCP 28718'; Protocol = 'TCP'; Port = 28718 },
    @{ Name = '通传 管理 TCP 28719'; Protocol = 'TCP'; Port = 28719 }
)

function Test-Admin {
    $id = [Security.Principal.WindowsIdentity]::GetCurrent()
    return ([Security.Principal.WindowsPrincipal]$id).IsInRole(
        [Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Get-TestRuleLeftover {
    # 只认 deps 下由 cargo 测试可执行文件触发的自动规则，避免误删用户自己建的规则
    Get-NetFirewallRule -DisplayName 'tc_core-*' -ErrorAction SilentlyContinue | Where-Object {
        $app = ($_ | Get-NetFirewallApplicationFilter).Program
        $app -like '*\deps\tc_core-*.exe'
    }
}

function Show-Status {
    Write-Output "== 通传按端口规则 =="
    $found = Get-NetFirewallRule -Group $group -ErrorAction SilentlyContinue
    if ($found) {
        $found | Select-Object DisplayName, Enabled, Direction, Action, Profile |
            Format-Table -AutoSize | Out-String | Write-Output
    } else {
        Write-Output "（尚未创建，运行 -Apply 建立）"
    }
    $leftover = @(Get-TestRuleLeftover)
    Write-Output "== 测试残留规则：$($leftover.Count) 条 tc_core-<hash> =="
    if ($leftover.Count -gt 0) {
        Write-Output "（可用 -CleanTestRules 清理；不清理也不影响使用）"
    }
}

function Invoke-Apply {
    if (-not (Test-Admin)) { throw '需要管理员 PowerShell：本脚本不会自己弹 UAC，请以管理员身份重开终端再运行' }
    foreach ($r in $rules) {
        Remove-NetFirewallRule -DisplayName $r.Name -ErrorAction SilentlyContinue
        New-NetFirewallRule -DisplayName $r.Name -Group $group -Direction Inbound `
            -Action Allow -Protocol $r.Protocol -LocalPort $r.Port `
            -Profile Private -RemoteAddress LocalSubnet | Out-Null
    }
    Write-Output "已建立 $($rules.Count) 条规则（组：$group，仅专用网络、仅本子网）。"
}

function Invoke-Remove {
    if (-not (Test-Admin)) { throw '需要管理员 PowerShell：本脚本不会自己弹 UAC，请以管理员身份重开终端再运行' }
    Remove-NetFirewallRule -Group $group -ErrorAction SilentlyContinue
    Write-Output "已撤销组 $group 下的规则。"
}

function Invoke-CleanTestRules {
    if (-not (Test-Admin)) { throw '需要管理员 PowerShell：本脚本不会自己弹 UAC，请以管理员身份重开终端再运行' }
    $leftover = @(Get-TestRuleLeftover)
    if ($leftover.Count -eq 0) { Write-Output '没有需要清理的 tc_core-<hash> 规则。'; return }
    Write-Output "将删除 $($leftover.Count) 条测试残留规则："
    $leftover | Select-Object DisplayName | Format-Table -AutoSize | Out-String | Write-Output
    $leftover | Remove-NetFirewallRule
    Write-Output '清理完成。'
}

if ($Apply) { Invoke-Apply }
if ($Remove) { Invoke-Remove }
if ($CleanTestRules) { Invoke-CleanTestRules }
if (-not ($Apply -or $Remove -or $CleanTestRules) -or $Status) { Show-Status }
