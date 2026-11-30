#!/bin/bash
# 卸载前：先停服务，并把身份/信任/配置备份出去。
# 飞牛 App Center / appcenter-cli 卸载会删掉 /vol1/@appdata/<app>（配置/身份/信任/队列都在那），
# 若不先备份，重装后指纹变了、所有已配对设备要重新配对，自定义端口/落点也全丢。
# 这里把关键数据复制到共享目录（@appshare，卸载不删），恢复时拷回即可。
#
# 关键：备份失败必须阻断卸载，不能像以前那样 `cp 2>/dev/null` 吞掉错误还继续——
# 那等于「以为备份了，其实平台删数据时什么都没留」，身份/信任不可逆丢失。
set -euo pipefail
APP_NAME="${TRIM_APPNAME:-tongchuan}"
APP_DIR="${TRIM_APPDEST:-/var/apps/${APP_NAME}}"
DATA_DIR="${TRIM_PKGVAR:-/vol1/@appdata/${APP_NAME}}"
SHARE_BASE="${TRIM_DATA_SHARE_PATHS:-/vol1/@appshare/${APP_NAME}}"
SHARE_BASE="${SHARE_BASE%%:*}"
[ -n "${SHARE_BASE}" ] || SHARE_BASE="/vol1/@appshare/${APP_NAME}"

[ -x "${APP_DIR}/cmd/main" ] && "${APP_DIR}/cmd/main" stop || true

if [ ! -d "${DATA_DIR}" ]; then
    echo "tongchuan uninstall: 数据目录不存在，无需备份 (${DATA_DIR})"
    exit 0
fi

BK="${SHARE_BASE}/卸载备份-$(date +%Y%m%d-%H%M%S)"
if ! mkdir -p "${BK}"; then
    echo "tongchuan uninstall: 无法创建备份目录 ${BK}，中止卸载以免丢数据" >&2
    exit 1
fi

backup_one() {
    # $1 = 数据目录下的相对路径
    local rel="$1"
    [ -e "${DATA_DIR}/${rel}" ] || return 0
    if ! cp -a "${DATA_DIR}/${rel}" "${BK}/"; then
        echo "tongchuan uninstall: 备份 ${rel} 失败，中止卸载以免丢数据（备份在 ${BK}）" >&2
        exit 1
    fi
    if [ ! -e "${BK}/${rel}" ]; then
        echo "tongchuan uninstall: 备份 ${rel} 后校验缺失，中止卸载" >&2
        exit 1
    fi
}

# 身份目录（identity.key/cer、trust.jsonl、manage.pwd）+ 配置 + 队列，整份留档
backup_one identity
backup_one config.toml
backup_one queue

# 关键身份文件最终校验：identity 目录存在就必须能看到 key 或 cer，否则说明没备全
if [ -d "${DATA_DIR}/identity" ]; then
    if ! ls "${BK}/identity/"* >/dev/null 2>&1; then
        echo "tongchuan uninstall: 备份后 identity 目录为空，中止卸载" >&2
        exit 1
    fi
fi

echo "tongchuan uninstall: 关键数据已备份到 ${BK}"
exit 0
