#!/bin/bash
# 卸载前：先停服务，并把身份/信任/配置备份出去。
# 飞牛 App Center / appcenter-cli 卸载会删掉 /vol1/@appdata/<app>（配置/身份/信任队列都在那），
# 若不先备份，重装后指纹变了、所有已配对设备要重新配对，自定义端口/落点也全丢。
# 这里把关键数据复制到共享目录（@appshare，卸载不删），恢复时拷回即可。
set -u
APP_NAME="${TRIM_APPNAME:-tongchuan}"
APP_DIR="${TRIM_APPDEST:-/var/apps/${APP_NAME}}"
DATA_DIR="${TRIM_PKGVAR:-/vol1/@appdata/${APP_NAME}}"
SHARE_BASE="${TRIM_DATA_SHARE_PATHS:-/vol1/@appshare/${APP_NAME}}"
SHARE_BASE="${SHARE_BASE%%:*}"
[ -n "${SHARE_BASE}" ] || SHARE_BASE="/vol1/@appshare/${APP_NAME}"

[ -x "${APP_DIR}/cmd/main" ] && "${APP_DIR}/cmd/main" stop

BK="${SHARE_BASE}/卸载备份-$(date +%Y%m%d-%H%M%S)"
mkdir -p "${BK}" 2>/dev/null
if [ -d "${DATA_DIR}" ]; then
    # 身份目录（identity.key/cer、trust.jsonl、manage.pwd）+ 配置 + 队列，整份留档
    cp -a "${DATA_DIR}/identity" "${BK}/" 2>/dev/null
    cp -a "${DATA_DIR}/config.toml" "${BK}/" 2>/dev/null
    cp -a "${DATA_DIR}/queue" "${BK}/" 2>/dev/null
    echo "tongchuan uninstall: 关键数据已备份到 ${BK}"
else
    echo "tongchuan uninstall: 数据目录不存在，无需备份 (${DATA_DIR})"
fi
exit 0
