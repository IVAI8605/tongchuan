#!/bin/bash
# 通传 NAS 守护进程在 fnOS 上的生命周期：start / stop / status / restart
# 由应用中心调用，也可手动 ./cmd/main restart。可写数据全部收进应用数据目录，不写死任何私有卷路径。
set -u
APP_NAME="${TRIM_APPNAME:-tongchuan}"
APP_DIR="${TRIM_APPDEST:-/var/apps/${APP_NAME}}"
DATA_DIR="${TRIM_PKGVAR:-/vol1/@appdata/${APP_NAME}}"
BIN="${APP_DIR}/bin/tc"
CFG="${DATA_DIR}/config.toml"
PID_FILE="${DATA_DIR}/daemon.pid"
OUT="${DATA_DIR}/logs/daemon.out"
# 接收落点：默认放在 fpk 声明的 data-share 共享目录下（默认子目录 通传接收），
# 用户在文件管理器可见；没有共享目录时才退回应用数据目录下的 received/。
RECV_DEFAULT="${DATA_DIR}/received"

mkdir -p "${DATA_DIR}" "${DATA_DIR}/identity" "${DATA_DIR}/logs" "${DATA_DIR}/queue" "${RECV_DEFAULT}" 2>/dev/null

# 可选：管理员若把旧设备身份放到 ${DATA_DIR}/.identity-import，首次启动前导入以延续原指纹（升级迁移用）。
# 私钥不进 fpk 包，只走本机数据目录；导入后把 import 目录改名留档。
IMPORT_DIR="${DATA_DIR}/.identity-import"
if [ -d "${IMPORT_DIR}" ] && [ -f "${IMPORT_DIR}/identity.cer" ]; then
    # 两个身份文件必须都拷成功才改名留档：拷失败还把 import 目录挪走，
    # 等于旧身份没了、新身份也没生成 —— 指纹变化，所有已配对设备全部失联。
    if cp -f "${IMPORT_DIR}/identity.cer" "${DATA_DIR}/identity/identity.cer" 2>/dev/null \
        && cp -f "${IMPORT_DIR}/identity.key" "${DATA_DIR}/identity/identity.key" 2>/dev/null \
        && [ -s "${DATA_DIR}/identity/identity.cer" ] && [ -s "${DATA_DIR}/identity/identity.key" ]; then
        [ -f "${IMPORT_DIR}/trust.jsonl" ] && cp -f "${IMPORT_DIR}/trust.jsonl" "${DATA_DIR}/identity/trust.jsonl" 2>/dev/null
        chmod 600 "${DATA_DIR}/identity"/* 2>/dev/null
        mv "${IMPORT_DIR}" "${IMPORT_DIR}.done.$(date +%s)" 2>/dev/null || true
        echo "imported identity from ${IMPORT_DIR}"
    else
        echo "WARN: 导入身份失败（源或目标是只读/满了），保留 ${IMPORT_DIR} 未动，稍后重试" >&2
    fi
fi

# 首次运行落一份可编辑配置：接收落点、端口都在这里，改完 restart 生效。
# 落点：用 data-share 共享目录（系统创建并对应用用户 ACL 授权，用户在文件管理器可见），可在其下加一个子目录名。
SHARE_DIR="${TRIM_DATA_SHARE_PATHS:-}"
SHARE_DIR="${SHARE_DIR%%:*}"
[ -n "${SHARE_DIR}" ] || SHARE_DIR="${DATA_DIR}"
SUB="通传接收"
if [ -s "${DATA_DIR}/.install-subdir" ]; then
    _s="$(head -n1 "${DATA_DIR}/.install-subdir" 2>/dev/null | tr -d '\r' | sed 's#[/\\].*##; s/^[[:space:]]*//; s/[[:space:]]*$//')"
    # 白名单：只留字母数字（含中文/UTF-8）、空格、_ - . 。
    # 子目录名会被拼进 TOML 与 shell 变量，含 $ ` " \ 等字符会破坏配置甚至被当作命令执行。
    _s="$(printf '%s' "${_s}" | tr -cd 'A-Za-z0-9_\-. \200-\377')"
    _s="$(printf '%s' "${_s}" | sed 's/^\.*//; s/\.*$//')"
    [ -n "${_s}" ] && [ "${_s}" != "." ] && [ "${_s}" != ".." ] && SUB="${_s}"
fi
DEST="${SHARE_DIR}/${SUB}"
[ -d "${DEST}" ] || mkdir -p "${DEST}" 2>/dev/null

# 信任模式：安装向导可选，缺省 closed（安全默认）
TRUST_MODE="closed"
if [ -s "${DATA_DIR}/.install-trust" ]; then
    _t="$(head -n1 "${DATA_DIR}/.install-trust" 2>/dev/null | tr -d '\r' | sed 's/[[:space:]]*$//')"
    [ "${_t}" = "open" ] && TRUST_MODE="open"
fi
# 传输端口：安装向导可选，缺省 28718（管理页固定 28719）。只接受 1024–65534 且不与管理页冲突的整数。
XFER_PORT=28718
WEB_PORT=28719
if [ -s "${DATA_DIR}/.install-port" ]; then
    _p="$(head -n1 "${DATA_DIR}/.install-port" 2>/dev/null | tr -d '\r' | sed 's/^[[:space:]]*//; s/[[:space:]]*$//')"
    case "${_p}" in
        ''|*[!0-9]*) ;;
        *)
            if [ "${_p}" -ge 1024 ] && [ "${_p}" -le 65534 ] && [ "${_p}" -ne "${WEB_PORT}" ]; then
                XFER_PORT="${_p}"
            fi
            ;;
    esac
fi
if [ ! -f "${CFG}" ]; then
    cat > "${CFG}" <<CFG
# 通传守护进程配置（应用中心生成，可直接编辑，改完 ./cmd/main restart 生效）
alias = "通传NAS"
listen = "0.0.0.0:${XFER_PORT}"
manage = "0.0.0.0:${WEB_PORT}"
# 接收落点：数据共享目录下的子目录（首次安装可命名）。要改就改这里并让 allow 同步。
destination = "${DEST}"
allow = ["${DEST}"]
identity_dir = "${DATA_DIR}/identity"
log_dir = "${DATA_DIR}/logs"
queue_dir = "${DATA_DIR}/queue"
log_days = 2
log_level = "info"
# 信任策略（上架要求：不可免鉴权访问）：
#   closed = 只放行已配对的设备（安全默认，陌生发送方需在管理页生成二维码配对或批准）
#   open   = 同网段发现即可传（免鉴权，仅自用/排障，公开分发不要用）
trust_mode = "${TRUST_MODE}"
streams = 4
# 哈希缓存默认关（与核心默认一致）。开启后，落点文件「大小不变 + mtime 秒级不变」时
# 会直接采信旧指纹判为已存在而跳过传输 —— cp -p 覆盖、从备份还原、同秒内重写都会命中，
# 结果是接收端少文件、发送端 verdict 仍是 OK，属静默漏传，与「绝不丢数据」红线冲突。
# 确实想要速度的用户可在管理页/配置里显式打开，风险自负。
hash_cache = false
CFG
    chmod 600 "${CFG}"
fi

# 配置备份最多留 5 份：迁移块在 .done 标记生成前每次 start 都会备一份，
# stop/start 循环多的机器能攒出十几个，小盘机器上纯属浪费。
backup_cfg() {
    # 备份名带纳秒：同一秒内多个迁移块会互相覆盖（实测 3 次备份只留 1 份）
    cp -f "${CFG}" "${CFG}.bak-$(date +%Y%m%d-%H%M%S-%N)" 2>/dev/null || return 0
    local n=0 f
    for f in $(ls -1t "${CFG}".bak-* 2>/dev/null); do
        n=$((n + 1))
        [ "${n}" -gt 5 ] && rm -f "${f}" 2>/dev/null
    done
    return 0
}

# 升级迁移：老版本默认端口 53318/53319 → 新默认 28718/28719；安装向导选了自定义传输端口则一并落盘。
if [ -f "${CFG}" ]; then
    _l="$(sed -n 's/^listen[[:space:]]*=[[:space:]]*"\(.*\)"/\1/p' "${CFG}" 2>/dev/null | head -n1)"
    if [ "${_l}" = "0.0.0.0:53318" ]; then
        cp -f "${CFG}" "${CFG}.bak-$(date +%Y%m%d-%H%M%S)" 2>/dev/null || true
        sed -i "s#^listen[[:space:]]*=.*#listen = \"0.0.0.0:${XFER_PORT}\"#" "${CFG}" 2>/dev/null \
            && echo "传输端口已从 53318 迁到 ${XFER_PORT}"
    fi
    _m="$(sed -n 's/^manage[[:space:]]*=[[:space:]]*"\(.*\)"/\1/p' "${CFG}" 2>/dev/null | head -n1)"
    if [ "${_m}" = "0.0.0.0:53319" ]; then
        cp -f "${CFG}" "${CFG}.bak-$(date +%Y%m%d-%H%M%S)" 2>/dev/null || true
        sed -i "s#^manage[[:space:]]*=.*#manage = \"0.0.0.0:${WEB_PORT}\"#" "${CFG}" 2>/dev/null \
            && echo "管理页端口已从 53319 迁到 ${WEB_PORT}"
    fi
    if [ -s "${DATA_DIR}/.install-port" ]; then
        backup_cfg
        if sed -i "s#^listen[[:space:]]*=.*#listen = \"0.0.0.0:${XFER_PORT}\"#" "${CFG}" 2>/dev/null; then
            echo "已应用安装向导的传输端口: ${XFER_PORT}"
            mv -f "${DATA_DIR}/.install-port" "${DATA_DIR}/.install-port.done" 2>/dev/null || true
        fi
    fi
fi

# 升级迁移：已有配置但旧落点不可写（如从 root 部署/私有卷迁来），一次性改到共享目录，避免无法接收。
# 只做一次（留标记）：否则外接盘/网络共享临时没挂载时，每次启动都会把用户自定义落点悄悄改掉。
if [ -f "${CFG}" ] && [ ! -f "${DATA_DIR}/.dest-migrated" ]; then
    _cur="$(sed -n 's/^destination[[:space:]]*=[[:space:]]*"\(.*\)"/\1/p' "${CFG}" 2>/dev/null | head -n1)"
    if [ -n "${_cur}" ] && ! { mkdir -p "${_cur}" 2>/dev/null && [ -w "${_cur}" ]; }; then
        backup_cfg
        # allow 可能是多行数组（用户手写常见）。只 sed 第一行会留下 "…", 和 ]，
        # 变成非法 TOML，daemon 直接起不来。这里整块删掉再追加一行。
        _tmp="$(mktemp "${CFG}.mig.XXXXXX" 2>/dev/null)" || _tmp=""
        if [ -n "${_tmp}" ]; then
            awk '
                skip { if ($0 ~ /\]/) { skip = 0 } ; next }
                /^[[:space:]]*allow[[:space:]]*=/ {
                    if ($0 !~ /\]/) { skip = 1 }
                    next
                }
                { print }
            ' "${CFG}" >"${_tmp}" 2>/dev/null \
                && sed -i "s#^destination[[:space:]]*=.*#destination = \"${DEST}\"#" "${_tmp}" 2>/dev/null \
                && printf 'allow = ["%s"]\n' "${DEST}" >>"${_tmp}" \
                && mv -f "${_tmp}" "${CFG}" \
                && echo "旧落点不可写，已改到 ${DEST}（仅此一次；以后不再自动改）"
            rm -f "${_tmp}" 2>/dev/null || true
        fi
        touch "${DATA_DIR}/.dest-migrated" 2>/dev/null || true
    fi
fi

# 升级迁移：把安装向导选的信任模式一次性写进已有配置（之后用户在管理页改的不再覆盖）。
if [ -s "${DATA_DIR}/.install-trust" ] && [ -f "${CFG}" ]; then
    _tm="$(head -n1 "${DATA_DIR}/.install-trust" 2>/dev/null | tr -d '\r' | sed 's/[[:space:]]*$//')"
    case "${_tm}" in
        open|closed)
            backup_cfg
            sed -i "s#^trust_mode[[:space:]]*=.*#trust_mode = \"${_tm}\"#" "${CFG}" 2>/dev/null \
                && echo "已应用安装向导的信任模式: ${_tm}"
            mv -f "${DATA_DIR}/.install-trust" "${DATA_DIR}/.install-trust.done" 2>/dev/null || true
            ;;
    esac
fi

# PID 复用防护：PID 文件残留后，该 PID 可能已被系统分配给别的进程。
# 只看 kill -0 会误判「已在运行」拒绝启动，stop 时还会误杀无关进程；
# 这里核对 /proc/<pid>/cmdline 里确实是本应用的 daemon 才算活着。
pid_is_ours() {
    local pid="$1"
    [ -n "${pid}" ] || return 1
    kill -0 "${pid}" 2>/dev/null || return 1
    # 必须锚定 argv 前两项（可执行文件 + 子命令）：纯子串匹配会把
    # `tc send /data/daemon/a.txt` 这类前台命令当成守护进程，导致 stop 误杀、
    # start 误判「已在运行」而拒绝启动。
    local exe="" sub=""
    exe="$(tr '\0' '\n' < "/proc/${pid}/cmdline" 2>/dev/null | sed -n '1p')" || return 1
    sub="$(tr '\0' '\n' < "/proc/${pid}/cmdline" 2>/dev/null | sed -n '2p')" || return 1
    [ "${exe}" = "${BIN}" ] && [ "${sub}" = "daemon" ] && return 0
    # 兼容经符号链接/相对路径启动的情况：仍要求第二项就是 daemon
    case "${exe}" in
        */"${BIN##*/}") [ "${sub}" = "daemon" ] && return 0 ;;
    esac
    return 1
}

running() { [ -f "${PID_FILE}" ] && pid_is_ours "$(cat "${PID_FILE}" 2>/dev/null)"; }

cur_dest() {
    local d
    d="$(sed -n 's/^destination[[:space:]]*=[[:space:]]*"\(.*\)"/\1/p' "${CFG}" 2>/dev/null | head -n1)"
    echo "${d:-${RECV_DEFAULT}}"
}

# 配置里的实际端口（listen/manage 都可改），读不到再回落到本次安装的默认值。
cfg_port() {
    local p
    p="$(sed -n "s/^${1}[[:space:]]*=[[:space:]]*\"[^\"]*:\([0-9][0-9]*\)\"/\1/p" "${CFG}" 2>/dev/null | head -n1)"
    echo "${p:-${2}}"
}

report() {
    local ip xp wp
    ip="$(ip -4 route get 1.1.1.1 2>/dev/null | sed -n 's/.* src \([0-9.]*\).*/\1/p' | head -n1)"
    [ -n "${ip}" ] || ip="NAS的地址"
    xp="$(cfg_port listen "${XFER_PORT}")"
    wp="$(cfg_port manage "${WEB_PORT}")"
    echo "  传输端口:   ${ip}:${xp}（TCP+UDP）"
    echo "  发现兼容:   UDP 53318（仅用于发现未升级的 0.20.x 旧客户端）"
    echo "  管理页:     http://${ip}:${wp}/（首次打开设置管理密码，之后密码登录）"
    echo "  接收落点:   $(cur_dest)（可在 ${CFG} 或管理页改）"
    echo "  数据目录:   ${DATA_DIR}"
}

start() {
    if running; then echo "already running (pid $(cat "${PID_FILE}"))"; report; return 0; fi
    if [ ! -x "${BIN}" ]; then echo "ERROR: 程序不存在或不可执行: ${BIN}"; return 1; fi
    mkdir -p "${DATA_DIR}/logs"
    # 并发 start（平台自动启动 + 用户手动）会各起一个 daemon 抢端口，
    # 后写的 PID 覆盖先写的 → status 说谎、端口被幽灵进程占着。
    # 用 mkdir 的原子性做互斥：拿不到锁就等一会儿再看。
    START_LOCK="${DATA_DIR}/.start.lock"
    local i got_lock=0
    for i in $(seq 1 30); do
        if mkdir "${START_LOCK}" 2>/dev/null; then
            echo "$$" >"${START_LOCK}/pid" 2>/dev/null || true
            got_lock=1; break
        fi
        # 锁目录残留：先核对持锁者是否还活着（pid_is_ours），活着就继续等，
        # 不给强夺——否则一次合法的慢 start（>2 分钟）会被第二个 start 抢锁，
        # 两个 daemon 同时起抢端口。只有「持锁者已死」或「锁陈旧且无人持有」才清。
        _lock_pid="$(cat "${START_LOCK}/pid" 2>/dev/null || true)"
        if [ -n "${_lock_pid}" ] && ! pid_is_ours "${_lock_pid}"; then
            rm -rf "${START_LOCK}" 2>/dev/null
            continue
        fi
        if [ -n "${_lock_pid}" ] && pid_is_ours "${_lock_pid}"; then
            sleep 1; continue
        fi
        # 没有 pid 文件的陈旧锁（上次在写 pid 前被杀）：超过 2 分钟才强夺
        if [ -n "$(find "${START_LOCK}" -maxdepth 0 -mmin +2 2>/dev/null)" ]; then
            rm -rf "${START_LOCK}" 2>/dev/null
            continue
        fi
        sleep 1
    done
    if [ "${got_lock}" != "1" ]; then
        echo "ERROR: 另一个 start 正在执行（锁 ${START_LOCK}），本次退出" >&2
        return 1
    fi
    # 不能用局部变量：trap 在函数返回后执行，local 已出作用域（set -u 下直接 unbound）。
    # 只删自己的锁：2 分钟强夺后，旧实例退出时不能把新实例的锁删掉。
    trap 'if [ "$(cat "${START_LOCK}/pid" 2>/dev/null)" = "$$" ]; then rm -rf "${START_LOCK}" 2>/dev/null; fi' EXIT
    if running; then echo "already running (pid $(cat "${PID_FILE}"))"; report; return 0; fi
    echo "===== $(date '+%Y-%m-%d %H:%M:%S') start =====" >> "${OUT}"
    nohup "${BIN}" daemon --config "${CFG}" >> "${OUT}" 2>&1 < /dev/null &
    echo $! > "${PID_FILE}"
    for i in $(seq 1 20); do
        running || { sleep 1; continue; }
        # 进程在且端口就绪即算起来（有 curl 就探一下 /api/health，没有就直接放过）
        if command -v curl >/dev/null 2>&1; then
            curl -fsS --max-time 2 -o /dev/null "http://127.0.0.1:$(cfg_port manage "${WEB_PORT}")/api/health" 2>/dev/null && break
        else
            break
        fi
        sleep 1
    done
    if running; then echo "started (pid $(cat "${PID_FILE}"))"; report; return 0; fi
    echo "start failed, 详见 ${OUT}"; return 1
}

stop() {
    if running; then
        local pid; pid="$(cat "${PID_FILE}")"
        # 再次确认是本应用的 daemon 才动手，避免 PID 复用误杀
        if pid_is_ours "${pid}"; then
            kill "${pid}" 2>/dev/null
            local i; for i in $(seq 1 10); do kill -0 "${pid}" 2>/dev/null || break; sleep 1; done
            kill -9 "${pid}" 2>/dev/null
        fi
    fi
    pkill -f "^${BIN} daemon" 2>/dev/null
    rm -f "${PID_FILE}"
    echo "stopped"
}

status() { if running; then echo "running (pid $(cat "${PID_FILE}"))"; return 0; else echo "stopped"; return 3; fi; }

case "${1:-start}" in
    start) start ;;
    stop) stop ;;
    status) status ;;
    restart) stop; sleep 1; start ;;
    *) echo "Usage: $0 {start|stop|status|restart}"; exit 1 ;;
esac

