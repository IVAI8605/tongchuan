#!/bin/bash
# 升级前：停旧进程，避免覆盖运行中的二进制。
# 不能拿 ${TRIM_APPDEST} 拼路径：平台上它是 target 目录（/vol1/@appcenter/<app>），
# cmd/ 实际在 /var/apps/<app>/cmd/，拼出来的路径根本不存在 → stop 永远被跳过，
# 旧守护进程还在跑，升级覆盖二进制时容易留下半新半旧的进程。
set -u
SELF_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
[ -x "${SELF_DIR}/main" ] && "${SELF_DIR}/main" stop
exit 0
