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

# 不能拿 ${TRIM_APPDEST} 拼路径：平台上它是 target 目录（/vol1/@appcenter/<app>），
# cmd/ 实际在 /var/apps/<app>/cmd/。拼错的话 stop 被静默跳过，卸载会在进程运行时删文件，
# 备份也可能拷到正在写的 trust.jsonl。直接按脚本自身位置找 main。
SELF_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
[ -x "${SELF_DIR}/main" ] && "${SELF_DIR}/main" stop || true

if [ ! -d "${DATA_DIR}" ]; then
    echo "tongchuan uninstall: 数据目录不存在，无需备份 (${DATA_DIR})"
    exit 0
fi

# 错误除了 stderr 还要写进平台日志文件，否则用户在应用中心只看到「卸载失败」看不到原因。
log_err() {
    echo "tongchuan uninstall: $1" >&2
    if [ -n "${TRIM_TEMP_LOGFILE:-}" ]; then
        echo "tongchuan uninstall: $1" >>"${TRIM_TEMP_LOGFILE}" 2>/dev/null || true
    fi
}

BK="${SHARE_BASE}/卸载备份-$(date +%Y%m%d-%H%M%S)"
if ! mkdir -p "${BK}"; then
    log_err "无法创建备份目录 ${BK}（共享目录不可写/未挂载）。若确认不需要备份，先 touch ${DATA_DIR}/.uninstall-force 再重试"
    if [ -f "${DATA_DIR}/.uninstall-force" ]; then
        log_err "检测到 ${DATA_DIR}/.uninstall-force，跳过备份继续卸载"
        exit 0
    fi
    exit 1
fi

# 关键数据（身份/配置）备份失败才阻断；队列/日志这类可再生的降级为 WARN，
# 否则一次 queue 拷贝瞬时失败就能把卸载永久锁死。
backup_one() {
    # $1 = 数据目录下的相对路径；$2 = critical|best-effort
    local rel="$1" level="${2:-critical}"
    [ -e "${DATA_DIR}/${rel}" ] || return 0
    if ! cp -a "${DATA_DIR}/${rel}" "${BK}/"; then
        if [ "${level}" = "critical" ]; then
            log_err "备份 ${rel} 失败，中止卸载以免丢数据（备份在 ${BK}）"
            exit 1
        fi
        log_err "备份 ${rel} 失败（可再生的数据，继续卸载）"
        return 0
    fi
    if [ ! -e "${BK}/${rel}" ]; then
        if [ "${level}" = "critical" ]; then
            log_err "备份 ${rel} 后校验缺失，中止卸载"
            exit 1
        fi
        log_err "备份 ${rel} 后校验缺失（可再生，继续卸载）"
    fi
}

# 身份目录（identity.key/cer、trust.jsonl、manage.pwd）+ 配置 必须留档；
# 队列、接收历史、旧配置备份属于可再生的，失败只记 WARN。
backup_one identity critical
backup_one config.toml critical
backup_one queue best-effort
backup_one received best-effort
backup_one logs best-effort
# 无 data-share 时 main.sh 的默认落点是 ${DATA_DIR}/通传接收（不是 received），
# 里面可能有已经收到的文件，卸载会被平台一起删掉。
backup_one 通传接收 best-effort
# 向导自定义的子目录（.install-subdir）：无 data-share 时落点是 ${DATA_DIR}/<自定义名>，
# 不备份就会在平台删 @appdata 时一起丢文件。用与 main.sh 相同的白名单清洗。
if [ -s "${DATA_DIR}/.install-subdir" ]; then
    _sub="$(head -n1 "${DATA_DIR}/.install-subdir" 2>/dev/null | tr -d '\r' | sed 's#[/\\].*##; s/^[[:space:]]*//; s/[[:space:]]*$//')"
    _sub="$(printf '%s' "${_sub}" | tr -cd 'A-Za-z0-9_\-. \200-\377')"
    _sub="$(printf '%s' "${_sub}" | sed 's/^\.*//; s/\.*$//')"
    if [ -n "${_sub}" ] && [ "${_sub}" != "." ] && [ "${_sub}" != ".." ] && [ "${_sub}" != "通传接收" ]; then
        backup_one "${_sub}" best-effort
    fi
fi

# 关键身份文件最终校验：只有「源里确实有东西」时才要求备份非空。
# 早期版本这里无条件要求非空，但 `cmd/main stop` 会先 mkdir -p identity，
# 于是「装完没启动过/端口被占没生成身份」的用户会得到一个空 identity 目录，
# 备份正常却判失败 -> 卸载被永久阻断，用户再也卸不掉。
# 判空用 ls -A：`*` 不匹配隐藏文件，会把「只有 .keep」这类情况误判为空。
if [ -d "${DATA_DIR}/identity" ]; then
    if [ -n "$(ls -A "${DATA_DIR}/identity" 2>/dev/null)" ]; then
        if [ -z "$(ls -A "${BK}/identity" 2>/dev/null)" ]; then
            echo "tongchuan uninstall: 源 identity 非空但备份为空，中止卸载" >&2
            exit 1
        fi
    fi
fi

echo "tongchuan uninstall: 关键数据已备份到 ${BK}"
exit 0
