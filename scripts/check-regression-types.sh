#!/usr/bin/env bash
# 把「已经踩过的 bug 类型」固化成静态检查，防止同类写法再回来。
# 为什么静态查而不是只靠测试：
#   - 平台语义类 bug（Windows 只读句柄 fsync）在 Linux 门禁机上跑测试根本复现不了；
#   - 测试数据转义、地址只取第一条这类问题，正常路径测试也照样绿。
# 每类都带 --self-test：先造一个反例证明检测确实会报，再造一个正例证明不误报。
# A–E（早期）：Windows 只读句柄、TOML 转义路径、域名只取第一条地址、try_lock 中毒、
# F–M（2026-12-03 七轮巡检沉淀）：shell 调用顺序、限流 key 含端口、比较早于限速、
# lossy 长度当偏移、截断只判变短、hash_cache 强开、读超时 None、Cookie 缺属性。
#
# 用法：bash scripts/check-regression-types.sh              # 扫当前仓库（0 = 干净）
#       bash scripts/check-regression-types.sh --self-test  # 自测
set -uo pipefail
cd "$(dirname "$0")/.."

# ---- A 类：只读句柄上做需要写权限的系统调用（Windows 会 ERROR_ACCESS_DENIED）----
# File::open / OpenOptions 不带 write(true) 时，紧跟的 sync_all/set_times/set_permissions
# 在 Windows 上必失败。显式 `let _ =` 忽略结果的 best-effort 调用放行。
check_win_readonly_handle() {
  awk '
  /File::open/ {
    if ($0 ~ /write\(true\)/) { start = 0; next }
    start = NR; buf = $0; left = 3; next
  }
  start {
    buf = buf "\n" $0; left--
    if (buf ~ /(sync_all|set_times|set_permissions)[[:space:]]*\(/) {
      if (buf !~ /write\(true\)/ && buf !~ /let _ =/)
        printf "%s:%d: 只读句柄上调用需要写权限的接口（Windows 报 ERROR_ACCESS_DENIED）\n", FILENAME, start
      start = 0; next
    }
    if (left <= 0) start = 0
  }
  ' "$1"

  awk '
  /OpenOptions::new[[:space:]]*\(\)/ {
    start = NR; buf = $0; left = 6; next
  }
  start {
    buf = buf "\n" $0; left--
    if (buf ~ /(sync_all|set_times|set_permissions)[[:space:]]*\(/) {
      if (buf !~ /write\(true\)/ && buf !~ /let _ =/)
        printf "%s:%d: OpenOptions 未带 write(true) 却做写权限调用\n", FILENAME, start
      start = 0; next
    }
    if (left <= 0) start = 0
  }
  ' "$1"
}

# ---- B 类：测试数据里 TOML 双引号包 Windows 路径（\U 之类会被当转义）----
# 只查测试代码：`xxx="{}"` + `.display()` 就是把本机路径塞进 TOML basic string 的写法。
# 用 grep -F 做字面子串匹配，避免反斜杠在正则里转义来转义去。
check_toml_escaped_path() {
  grep -nF '=\"{}\"' "$1" 2>/dev/null | grep -F '.display()' \
    | sed "s|^|$1:|"
}

# ---- C 类：域名解析后只取第一条地址，不重试其余 ----
# 只允许 collect 后逐个尝试；`.next()` 直接接在 to_socket_addrs 后面就是问题写法。
check_single_address_only() {
  awk '
  /to_socket_addrs[[:space:]]*\(/ {
    if ($0 ~ /collect[[:space:]]*\(/ || $0 ~ /for /) next
    start = NR; buf = $0; left = 2
    if (buf ~ /\.next[[:space:]]*\(/) { printf "%s:%d: to_socket_addrs 只取第一条地址\n", FILENAME, start; start = 0 }
    next
  }
  start {
    buf = buf "\n" $0; left--
    if (buf ~ /\.next[[:space:]]*\(/ || buf ~ /\.nth[[:space:]]*\(/) {
      if (buf !~ /collect[[:space:]]*\(/) printf "%s:%d: to_socket_addrs 只取一条地址\n", FILENAME, start
      start = 0; next
    }
    if (left <= 0) start = 0
  }
  ' "$1"
}

# ---- E 类：`try_lock()` 的 Err 被一把 map_err 当「忙」----
# try_lock 有两种 Err：WouldBlock（真有人在下载）和 Poisoned（上一个持锁线程 panic 过）。
# 用 `.map_err(|_| "正在下载")` 一把抓，等于一次 panic 之后永久拒绝服务，只能重启进程。
# 正解：match 出 TryLockError::WouldBlock，Poisoned 用 into_inner() 接着干。
# 只看 try_lock 后 4 行内有没有 map_err，窗口里有 Poison 就不算（说明区分了）。
check_lock_poison_as_busy() {
  awk '
  /try_lock[[:space:]]*\(/ {
    start = NR; buf = $0; left = 4; next
  }
  start {
    buf = buf "\n" $0; left--
    if (buf ~ /map_err/) {
      if (buf !~ /Poison/)
        printf "%s:%d: try_lock 用 map_err 吞掉 Err（锁中毒会被当成忙，永久拒绝服务）\n", FILENAME, start
      start = 0; next
    }
    if (left <= 0) start = 0
  }
  ' "$1"
}

# ---- F 类：shell 顶层代码在函数定义之前调用它 ----
# 真实事故（v1.8.5 修的 H1）：fpk/cmd/main.sh 的 backup_cfg 定义在 103 行，
# 三个迁移块在 117/123/129 行就调用了它 —— bash 顺序执行、不预定义后文函数，
# 结果「改配置前备份」全部 command not found，等于没备份。
# 函数体内的互调/递归是合法的（等所有定义加载完才执行），只查顶层调用；
# 注释和函数定义行不算调用。
check_shell_call_before_def() {
  awk '
  FNR==NR {
    if ($0 ~ /^[a-zA-Z_][a-zA-Z0-9_]*[[:space:]]*\([[:space:]]*\)[[:space:]]*\{?/) {
      n=$0; sub(/[[:space:]]*\(.*/, "", n); def[n]=FNR
    }
    next
  }
  /^[[:space:]]*#/ { next }
  /^[a-zA-Z_][a-zA-Z0-9_]*[[:space:]]*\([[:space:]]*\)[[:space:]]*\{/ {
    depth=1
    if ($0 ~ /\}[[:space:]]*$/) depth=0
    next
  }
  depth>0 {
    o=gsub(/\{/,"{"); c=gsub(/\}/,"}")
    depth+=o-c
    if (depth<0) depth=0
    next
  }
  {
    for (n in def) {
      if (FNR>=def[n]) continue
      if ($0 ~ ("(^|[^A-Za-z0-9_])" n "([^A-Za-z0-9_]|$)")) {
        printf "%s:%d: 顶层在定义(行%d)之前调用函数 %s（bash 顺序执行，会 command not found）\n", FILENAME, FNR, def[n], n
        break
      }
    }
  }
  ' "$1" "$1"
}

# ---- G 类：限流 key 直接用 peer 原串（IP:端口）----
# 真实事故（v1.8.7 修的 H1）：桶键用 SocketAddr::to_string()="1.2.3.4:54321"，
# 攻击者每开一条连接换一个源端口就换一个桶，6 位静态配对码可在线穷举。
# 正确写法必须经归一化（pair_bucket_key / .ip() / split）。
check_rate_key_includes_port() {
  awk '
  /^[[:space:]]*(pub[[:space:]]+)?fn[[:space:]]/ { next }
  /let[[:space:]]+key[[:space:]]*=[[:space:]]*peer/ {
    if ($0 !~ /bucket_key|\.ip\(\)|rsplit_once|split/)
      printf "%s:%d: 限流 key 直接用 peer 原串（含端口，换端口即绕过）\n", FILENAME, NR
    next
  }
  /let[[:space:]]+key[[:space:]]*=[[:space:]]*.*peer\.unwrap_or/ {
    if ($0 !~ /bucket_key|\.ip\(\)/)
      printf "%s:%d: 限流 key 用 peer.unwrap_or 原串（含端口）\n", FILENAME, NR
  }
  ' "$1"
}

# ---- H 类：配对码比较早于限速 ----
# 真实事故（v1.8.6 修的 H2）：先 ct_eq 再判失败计数，错码只是换个文案，
# 每次连接仍然比较一次，速率没被限制。必须「先限速，再比较」。
check_throttle_after_compare() {
  awk '
  /^[[:space:]]*\/\// { next }
  /^[[:space:]]*(pub[[:space:]]+)?fn[[:space:]]/ { next }
  /let[[:space:]]+pair_ok/ || /ct_eq[[:space:]]*\(/ { if (!cmp) cmp=NR }
  /pair_throttled[[:space:]]*\(/ || /fail_limited[[:space:]]*\(/ || /\.throttled[[:space:]]*\(/ {
    if (!thr) thr=NR
  }
  END {
    if (cmp && thr && cmp < thr)
      printf "%s:%d: 配对码比较(行%d)早于限速(行%d)，限速挡不住穷举\n", FILENAME, cmp, cmp, thr
  }
  ' "$1"
}

# ---- I 类：把 from_utf8_lossy 结果的长度当文件偏移 ----
# 真实事故（v1.8.8 修的中危）：非法 UTF-8 被替换成 3 字节 U+FFFD，
# 按 lossy 字符串的 .len() 推进 offset 会越过真实 EOF，之后追加的事件全被跳过。
# 只盯「lossy 结果变量本身的 .len()」；对原始 buf 取 len() 是正确写法。
check_lossy_len_as_offset() {
  awk '
  /^[[:space:]]*\/\// { next }
  /String::from_utf8_lossy/ {
    # 链式写法只有在最外层右括号之后紧跟 .len() 才算；参数里嵌套的
    # `from_utf8_lossy(&chunk[..chunk.len()-1])` 那个 .len() 是 chunk 的，不是结果的。
    lastparen=0
    for (i=1;i<=length($0);i++) if (substr($0,i,1)==")") lastparen=i
    pos=index($0,".len")
    if (pos>0 && pos>lastparen && $0 ~ /\.len[[:space:]]*\(/) {
      printf "%s:%d: from_utf8_lossy 结果链式取 .len() 当字节长度（U+FFFD 会撑大）\n", FILENAME, NR
      next
    }
    nm=""
    if (match($0,/let[[:space:]]+[A-Za-z_][A-Za-z0-9_]*[[:space:]]*=/)) {
      s=substr($0,RSTART,RLENGTH); sub(/^let[[:space:]]+/,"",s); sub(/[[:space:]]*=$/,"",s); nm=s
    }
    start=NR; buf=$0; left=6; next
  }
  start {
    buf=buf"\n"$0; left--
    if (nm!="" && buf ~ (nm "\\.len[[:space:]]*\\(")) {
      printf "%s:%d: lossy 结果 %s 的 .len() 被当字节长度（U+FFFD 会撑大）\n", FILENAME, start, nm
      start=0; next
    }
    if (left<=0) start=0
  }
  ' "$1"
}

# ---- J 类：截断检测只判「变短」，漏判等长覆盖 ----
# 真实事故（v1.8.8）：if len < offset 只在文件变短时重建，
# 外部等长重写（编辑器、恢复备份）时前缀事件全部不生效。
check_truncation_only_shrink() {
  grep -nE 'if[[:space:]]+len[[:space:]]*<[[:space:]]*[A-Za-z_][A-Za-z0-9_]*\.offset' "$1" 2>/dev/null \
    | grep -vE '^[[:space:]]*[0-9]+:[[:space:]]*//' | sed "s|^|$1:|"
}

# ---- K 类：fpk 脚本硬编码 hash_cache = true ----
# 真实事故：hash_cache 靠「路径+大小+秒级 mtime」采信指纹，会把改过内容的文件
# 当成没变、跳过传输却仍报 verdict=OK（静默漏传）。默认是 false，脚本不许强开。
check_hash_cache_forced() {
  # 只查真正的配置片段赋值（行首），不查注释里的说明；脚本自身的字面量在缩进后，也不算
  grep -nE '^[[:space:]]*hash_cache[[:space:]]*=[[:space:]]*true' "$1" 2>/dev/null | sed "s|^|$1:|"
}

# ---- L 类：数据连接 set_read_timeout(None) ----
# 真实事故（v1.8.5 修的中危）：取消读超时后，对端连上不发数据（不发 RST），
# read_frame 永久阻塞、占死一个会话名额，任何同网段设备都能做到。
check_read_timeout_none() {
  grep -nE '\.set_read_timeout[[:space:]]*\([[:space:]]*None[[:space:]]*\)' "$1" 2>/dev/null \
    | grep -vE '^[[:space:]]*[0-9]+:[[:space:]]*//' | sed "s|^|$1:|"
}

# ---- M 类：会话 Cookie 缺 HttpOnly / SameSite ----
# 真实事故（v1.8.3）：Cookie 没属性，同站不同端口的应用可借管理员浏览器发写请求。
check_cookie_flags() {
  grep -nF 'format!("manage_session={sid}' "$1" 2>/dev/null | while IFS= read -r line; do
    if ! echo "$line" | grep -q 'HttpOnly' || ! echo "$line" | grep -q 'SameSite'; then
      printf '%s:%s: 会话 Cookie 缺 HttpOnly/SameSite\n' "$1" "${line%%:*}"
    fi
  done
}

# ---- N 类：gate.sh 中间日志写死 /tmp（违反「构建缓存不写系统盘」）----
check_gate_tmp_log() {
  grep -nE '(>|>>)[[:space:]]*/tmp/' "$1" 2>/dev/null | sed "s|^|$1:|"
}

# ---- O 类：i64 时间直接相加（构造过的二维码可溢出，过期判成永不过期）----
check_i64_time_add() {
  grep -nE 'now[[:space:]]*>[[:space:]]*[A-Za-z_][A-Za-z0-9_.]*[[:space:]]*\+[[:space:]]*[A-Z_]+' "$1" 2>/dev/null \
    | grep -v 'saturating_add' | grep -vE '^[[:space:]]*[0-9]+:[[:space:]]*//' | sed "s|^|$1:|"
}

# ---- P 类：环境变量解析用 filter_map 逐项丢弃（部分写坏悄悄缩短重试表）----
check_partial_env_parse() {
  grep -nE 'filter_map\([^)]*parse::' "$1" 2>/dev/null | sed "s|^|$1:|"
}

# ---- Q 类：verify.ps1 SKIP 仍 exit 0（TOTAL 显示 FAIL 但脚本返回成功）----
check_ps_skip_exit() {
  grep -nE 'if \(\$failed -gt 0\)[[:space:]]*\{' "$1" 2>/dev/null | sed "s|^|$1:|"
}

# ---- R 类：URL 用子串匹配域名（evil.com/123pan.com 被当官方镜像）----
check_url_substring_match() {
  grep -nE 'lower\.contains\("[^"]*\.com"\)|\.contains\("[^"]*\.com"\)' "$1" 2>/dev/null \
    | grep -vE '^[[:space:]]*[0-9]+:[[:space:]]*//' | sed "s|^|$1:|"
}

# ---- S 类：从对端来的时间值直接相加（i64 溢出，过期判成永不过期）----
# 与 O 类不同：O 只查 now > exp + CONST；这里查任何对端字段 + 常量的比较。
check_untrusted_time_add() {
  grep -nE '(exp|expires|expiry)[[:space:]]*\+[[:space:]]*[A-Z_]+' "$1" 2>/dev/null \
    | grep -v 'saturating_add' | grep -vE '^[[:space:]]*[0-9]+:[[:space:]]*//' | sed "s|^|$1:|"
}

# ---- T 类：panic hook 断言退出码（catch_unwind 捕获时进程并未退出）----
check_panic_hook_exitcode() {
  grep -nE '崩溃退出.*退出码' "$1" 2>/dev/null \
    | grep -vE 'assert!|test|测试' | sed "s|^|$1:|"
}

# ---- U 类：诊断导出未脱敏的 peer_id ----
check_diag_peer_id_leak() {
  # 只查 diag.rs 的 redact_history：里面若出现 peer_id 字段的读取却没截短就报。
  # 数据结构定义（daemon.rs）和调用方（main.rs）不算。
  case "$1" in *diag.rs) ;; *) return 0 ;; esac
  awk '
  /fn redact_history/ { in_fn=1 }
  in_fn { buf=buf"\n"$0 }
  in_fn && /^}/ {
    if (buf ~ /peer_id/ && buf !~ /take[[:space:]]*\(/) {
      printf "%s: diag redact_history 导出 peer_id 但未见截短\n", FILENAME
    }
    in_fn=0; buf=""
  }
  in_fn && /\}[[:space:]]*$/ && $0 !~ /^[[:space:]]*\}/ {
    if (buf ~ /peer_id/ && buf !~ /take[[:space:]]*\(/) {
      printf "%s: diag redact_history 导出 peer_id 但未见截短\n", FILENAME
    }
    in_fn=0; buf=""
  }
  ' "$1"
}

# ---- V 类：路径逐段校验但缺总长上限（深路径发到 Windows 创建失败）----
check_no_path_total_limit() {
  if grep -q 'MAX_SEGMENT_LEN' "$1" 2>/dev/null && ! grep -q 'MAX_REL_PATH_BYTES' "$1" 2>/dev/null; then
    echo "$1: 只校验单段长度，缺整条路径总长上限"
  fi
}

# ---- W 类：无障碍保活用 typeAllMask + 空回调（每次界面事件都唤醒进程）----
check_a11y_allmask() {
  grep -rn 'accessibilityEventTypes="typeAllMask"' android/app/src/main/res/xml/ 2>/dev/null \
    | sed "s|^|$PWD/|"
}

# ---- X 类：Activity onDestroy 置取消发送标志（recreate 会截断多目标发送）----
check_ondestroy_abort() {
  awk '
  /void onDestroy[[:space:]]*\(/ { in_fn=1 }
  in_fn { buf=buf"\n"$0 }
  in_fn && /sendAborted[[:space:]]*=/ {
    if ($0 !~ /^[[:space:]]*\/\//) printf "%s: onDestroy 里置 sendAborted（recreate 会截断发送）\n", FILENAME
  }
  in_fn && /^[[:space:]]*}/ { in_fn=0; buf="" }
  ' "$1"
}

# ---- Y 类：file:// 分享未排除应用私有目录（identity.key 可被外送）----
check_file_uri_private() {
  awk '
  index($0, "file\".equals(uri.getScheme())") {
    start=NR; buf=$0; left=12; next
  }
  start {
    buf=buf"\n"$0; left--
    if (buf ~ /getFilesDir|dataDir/) { start=0; next }
    if (left<=0) { report(); start=0 }
  }
  function report() {
    if (start>0) printf "%s:%d: file:// 分支未排除应用私有目录\n", FILENAME, start
  }
  END { report() }
  ' "$1"
}

# ---- Z 类：截图 markSeen 后发送失败不撤销（永不补发）----
check_screenshot_seen() {
  awk '
  /markSeen\(key\)/ { seen_line=NR }
  /unmarkSeen\(key\)/ { unseen=1 }
  END {
    if (seen_line && !unseen) printf "%s:%d: markSeen 后未见 unmarkSeen（截图失败永不补发）\n", FILENAME, seen_line
  }
  ' "$1"
}

# 把命令替换结果按行收进数组：原来的 hits+=$(...) 会吃掉换行，
# 多条命中拼成一行，定位很慢。
add_hits() {
  local out="$1"
  [ -z "$out" ] && return 0
  while IFS= read -r line; do
    [ -n "$line" ] && hits+=("$line")
  done <<< "$out"
}

# ---- AD 类：OpsLog.append 必须是 3 参数（ctx, op, JSONObject）----
# 真实事故（本轮真机构建抓到）：ScreenshotWatcher 写了 2 参数，NAS 侧 gate 只跑 JVM 单测
# 不编译安卓 Java，所以漏过；PC 真机 gradle assembleRelease 才报「argument lists differ in length」。
check_opslog_arity() {
  grep -nE 'OpsLog\.append\(' "$1" 2>/dev/null \
    | grep -vE '^[[:space:]]*[0-9]+:[[:space:]]*//' \
    | while IFS= read -r line; do
        args=${line#*OpsLog.append(}; args=${args%%)*}
        commas=$(printf '%s' "$args" | tr -cd ',' | wc -c | tr -d ' ')
        if [ "$commas" != "2" ]; then
          printf '%s:%s: OpsLog.append 参数个数不对（应为 3 个，实际逗号数 %s）\n' "$1" "${line%%:*}" "$commas"
        fi
      done
}

# ---- AC 类：/api/setup 只判 loopback 不判代理头（反代后外网可抢设管理密码）----
check_setup_no_proxy_guard() {
  if grep -q 'fn handle_setup' "$1" 2>/dev/null \
    && ! grep -q 'x-forwarded-for' "$1" 2>/dev/null; then
    echo "$1: handle_setup 未识别代理转发头（反向代理后 loopback 检查失效）"
  fi
}

# ---- AB 类：gate.sh 自身语法必须过 bash -n ----
# 真实事故（本轮）：JNI 检查的 awk 单引号块里混进一个英文单引号（<'local>），
# shell 提前闭合引号导致 gate.sh 运行到一半 syntax error 退出（GATE_EXIT=2），
# 而 bash -n 没进门禁，是提交前手工发现才补上。
check_gate_syntax() {
  bash -n scripts/gate.sh 2>&1 | sed 's|^|gate.sh 语法错误: |'
}

# ---- AA 类：私钥检测只扫索引、不扫 git 历史（泄露动机正是历史里的私钥）----
check_private_keys_no_history() {
  if [ -f scripts/check-private-keys.sh ] && ! grep -q 'rev-list --objects' scripts/check-private-keys.sh 2>/dev/null; then
    echo "scripts/check-private-keys.sh: 私钥检测未扫 git 历史"
  fi
}

scan_repo() {
  local -a hits=()
  # 同 check-private-keys：git 不可用或索引为空时不能返回「干净」
  if ! git rev-parse --git-dir >/dev/null 2>&1 || [ "$(git ls-files '*.rs' | wc -l | tr -d ' ')" = "0" ]; then
    echo "无法扫描：不是 git 工作区或索引里没有 .rs 文件"
    return 1
  fi
  while IFS= read -r f; do
    add_hits "$(check_win_readonly_handle "$f")"
    add_hits "$(check_toml_escaped_path "$f")"
    add_hits "$(check_single_address_only "$f")"
    add_hits "$(check_lock_poison_as_busy "$f")"
    add_hits "$(check_rate_key_includes_port "$f")"
    add_hits "$(check_throttle_after_compare "$f")"
    add_hits "$(check_lossy_len_as_offset "$f")"
    add_hits "$(check_truncation_only_shrink "$f")"
    add_hits "$(check_read_timeout_none "$f")"
    add_hits "$(check_cookie_flags "$f")"
    add_hits "$(check_i64_time_add "$f")"
    add_hits "$(check_partial_env_parse "$f")"
    add_hits "$(check_url_substring_match "$f")"
    add_hits "$(check_untrusted_time_add "$f")"
    add_hits "$(check_panic_hook_exitcode "$f")"
    add_hits "$(check_diag_peer_id_leak "$f")"
    add_hits "$(check_no_path_total_limit "$f")"
  done < <(git ls-files '*.rs')
  while IFS= read -r f; do
    add_hits "$(check_ondestroy_abort "$f")"
    add_hits "$(check_file_uri_private "$f")"
    add_hits "$(check_screenshot_seen "$f")"
  done < <(git ls-files 'android/app/src/main/java/**/*.java')
  # fpk/cmd 的 shell 脚本：函数定义顺序 + hash_cache 强开（Linux 上跑测试挡不住）
  while IFS= read -r f; do
    add_hits "$(check_shell_call_before_def "$f")"
  done < <(git ls-files '*.sh')
  # hash_cache 只写在 fpk/cmd 的配置片段里，且检查脚本自身带自测字面量，限定路径避免自扫
  while IFS= read -r f; do
    add_hits "$(check_hash_cache_forced "$f")"
  done < <(git ls-files 'fpk/cmd/*.sh')
  # gate.sh 自身的中间日志路径
  for f in scripts/gate.sh; do add_hits "$(check_gate_tmp_log "$f")"; done
  # 安卓保活配置
  add_hits "$(check_a11y_allmask)"
  # .ps1 里也会拼 TOML（verify.ps1 的 daemon 配置），双引号路径同样会踩转义坑
  while IFS= read -r f; do
    add_hits "$(grep -nE 'destination[[:space:]]*=[[:space:]]*"' "$f" 2>/dev/null | sed "s|^|$f:|")"
    add_hits "$(check_ps_skip_exit "$f")"
  done < <(git ls-files '*.ps1')
  [ "${#hits[@]}" -eq 0 ] || { printf '%s\n' "${hits[@]}"; return 1; }
  return 0
}

self_test() {
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT

  # A 反例 / 正例
  cat > "$tmp/bad_a.rs" <<'EOF'
fn bad(p: &std::path::Path) -> std::io::Result<()> {
    let f = std::fs::File::open(p)?;
    f.sync_all()
}
EOF
  cat > "$tmp/good_a.rs" <<'EOF'
fn good(p: &std::path::Path) -> std::io::Result<()> {
    std::fs::OpenOptions::new().read(true).write(true).open(p)?.sync_all()
}
EOF
  # B 反例 / 正例
  cat > "$tmp/bad_b.rs" <<'EOF'
fn w(f: &mut String, dir: &std::path::Path) {
    writeln!(f, "destination=\"{}\"", dir.display()).unwrap();
}
EOF
  cat > "$tmp/good_b.rs" <<'EOF'
fn w(f: &mut String, dir: &std::path::Path) {
    writeln!(f, "destination='{}'", dir.display()).unwrap();
}
EOF
  # C 反例 / 正例
  cat > "$tmp/bad_c.rs" <<'EOF'
fn c(host: &str) -> std::io::Result<()> {
    let addr = (host, 443).to_socket_addrs()?.next();
    let _ = addr;
    Ok(())
}
EOF
  cat > "$tmp/good_c.rs" <<'EOF'
fn c(host: &str) -> std::io::Result<()> {
    let addrs: Vec<_> = (host, 443).to_socket_addrs()?.collect();
    for _a in addrs {}
    Ok(())
}
EOF
  # E 反例：一把 map_err 把 Poisoned 也当「忙」
  cat > "$tmp/bad_e.rs" <<'EOF'
fn e(m: &std::sync::Mutex<()>) -> Result<(), String> {
    let _g = m
        .try_lock()
        .map_err(|_| "已有任务在跑".to_string())?;
    Ok(())
}
EOF
  # E 正例 1：区分 WouldBlock / Poisoned
  cat > "$tmp/good_e1.rs" <<'EOF'
fn e(m: &std::sync::Mutex<()>) -> Result<(), String> {
    let _g = match m.try_lock() {
        Ok(g) => g,
        Err(std::sync::TryLockError::WouldBlock) => return Err("已有任务在跑".to_string()),
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
    };
    Ok(())
}
EOF
  # E 正例 2：文件锁 try_lock，语义不同，不该误报
  cat > "$tmp/good_e2.rs" <<'EOF'
fn e(f: &std::fs::File) -> bool {
    match f.try_lock() {
        Ok(()) => true,
        Err(_) => false,
    }
}
EOF

  # F 反例：顶层先调用后定义
  cat > "$tmp/bad_f.sh" <<'EOF'
#!/bin/bash
backup_cfg
backup_cfg() { echo backup; }
EOF
  cat > "$tmp/good_f.sh" <<'EOF'
#!/bin/bash
backup_cfg() { echo backup; }
helper() { backup_cfg; }
backup_cfg
EOF
  # G 反例 / 正例：限流 key
  cat > "$tmp/bad_g.rs" <<'EOF'
fn g(peer: Option<&str>) -> String {
    let key = peer.unwrap_or("unknown").to_string();
    key
}
EOF
  cat > "$tmp/good_g.rs" <<'EOF'
fn g(peer: Option<&str>) -> String {
    let key = Self::pair_bucket_key(peer);
    key
}
EOF
  # H 反例 / 正例：比较与限速顺序
  cat > "$tmp/bad_h.rs" <<'EOF'
fn h(expected: &str, got: &str) {
    let pair_ok = ct_eq(expected.as_bytes(), got.as_bytes());
    if !pair_ok && self.pair_throttled(peer) { return; }
}
EOF
  cat > "$tmp/good_h.rs" <<'EOF'
fn h(expected: &str, got: &str) {
    if self.pair_throttled(peer) { return; }
    let pair_ok = ct_eq(expected.as_bytes(), got.as_bytes());
}
EOF
  # I 反例 / 正例：lossy 长度
  cat > "$tmp/bad_i.rs" <<'EOF'
fn i(buf: &[u8], offset: &mut u64) {
    let text = String::from_utf8_lossy(buf);
    *offset += text.len() as u64;
}
EOF
  cat > "$tmp/good_i.rs" <<'EOF'
fn i(buf: &[u8], offset: &mut u64) {
    let text = String::from_utf8_lossy(buf);
    let _ = text;
    *offset += buf.len() as u64;
}
EOF
  # J 反例 / 正例：截断检测
  cat > "$tmp/bad_j.rs" <<'EOF'
fn j(len: u64, offset: u64) {
    if len < g.offset { rebuild(); }
}
EOF
  cat > "$tmp/good_j.rs" <<'EOF'
fn j(len: u64, offset: u64) {
    if len <= g.offset && g.offset > 0 { rebuild(); }
}
EOF
  # K 反例 / 正例：hash_cache 强开
  cat > "$tmp/bad_k.sh" <<'EOF'
hash_cache = true
EOF
  cat > "$tmp/good_k.sh" <<'EOF'
hash_cache = false
EOF
  # L 反例 / 正例：读超时 None
  cat > "$tmp/bad_l.rs" <<'EOF'
fn l(s: &mut TcpStream) { s.set_read_timeout(None).unwrap(); }
EOF
  cat > "$tmp/good_l.rs" <<'EOF'
fn l(s: &mut TcpStream) { s.set_read_timeout(Some(Duration::from_secs(600))).unwrap(); }
EOF
  # M 反例 / 正例：Cookie 缺属性
  cat > "$tmp/bad_m.rs" <<'EOF'
fn m(sid: &str) { let cookie = format!("manage_session={sid}; Path=/"); }
EOF
  cat > "$tmp/good_m.rs" <<'EOF'
fn m(sid: &str) { let cookie = format!("manage_session={sid}; Path=/; HttpOnly; SameSite=Strict"); }
EOF
  # N 反例 / 正例：中间日志写 /tmp
  cat > "$tmp/bad_n.sh" <<'EOF'
cargo test >/tmp/tc_test.$$ 2>&1
EOF
  cat > "$tmp/good_n.sh" <<'EOF'
cargo test >"$TMPDIR"/tc_test.$$ 2>&1
EOF
  # O 反例 / 正例：i64 时间相加
  cat > "$tmp/bad_o.rs" <<'EOF'
fn o(now: i64, exp: i64) -> bool { now > exp + SKEW_SECS }
EOF
  cat > "$tmp/good_o.rs" <<'EOF'
fn o(now: i64, exp: i64) -> bool { now > exp.saturating_add(SKEW_SECS) }
EOF
  # P 反例 / 正例：环境变量部分解析
  cat > "$tmp/bad_p.rs" <<'EOF'
fn p(spec: &str) -> Vec<u64> { spec.split(',').filter_map(|p| p.parse::<u64>().ok()).collect() }
EOF
  cat > "$tmp/good_p.rs" <<'EOF'
fn p(spec: &str) -> Vec<u64> { spec.split(',').map(|p| p.parse().unwrap()).collect() }
EOF
  # Q 反例 / 正例：SKIP 仍 exit 0
  cat > "$tmp/bad_q.ps1" <<'EOF'
if ($failed -gt 0) { exit 1 }
exit 0
EOF
  cat > "$tmp/good_q.ps1" <<'EOF'
if ($failed -gt 0 -or $skipped -gt 0) { exit 1 }
exit 0
EOF
  # R 反例 / 正例：URL 子串匹配域名
  cat > "$tmp/bad_r.rs" <<'EOF'
fn r(token: &str) -> bool { token.to_lowercase().contains("123pan.com") }
EOF
  cat > "$tmp/good_r.rs" <<'EOF'
fn r(host: &str) -> bool { host == "123pan.com" || host.ends_with(".123pan.com") }
EOF
  # S 反例 / 正例：对端时间值直接相加
  cat > "$tmp/bad_s.rs" <<'EOF'
fn s(now: i64, exp: i64) -> bool { now > exp + SKEW }
EOF
  cat > "$tmp/good_s.rs" <<'EOF'
fn s(now: i64, exp: i64) -> bool { now > exp.saturating_add(SKEW) }
EOF
  # T 反例 / 正例：panic hook 断言退出码
  cat > "$tmp/bad_t.rs" <<'EOF'
fn t() { let m = format!("崩溃退出 退出码=101"); record(m); }
EOF
  cat > "$tmp/good_t.rs" <<'EOF'
fn t() { let m = format!("panic 记录（未捕获时默认退出码 101）"); record(m); }
EOF
  # U 反例 / 正例：diag peer_id 脱敏（文件名必须是 diag.rs）
  cat > "$tmp/bad_u.rs" <<'EOF'
fn redact_history(v: &mut Value) { let _ = v.get_mut("peer_id"); }
EOF
  cat > "$tmp/good_u.rs" <<'EOF'
fn redact_history(v: &mut Value) { let p = v.get_mut("peer_id"); let s: String = p.chars().take(4).collect(); }
EOF
  # V 反例 / 正例：路径总长
  cat > "$tmp/bad_v.rs" <<'EOF'
const MAX_SEGMENT_LEN: usize = 255;
fn v(rel: &str) -> bool { rel.len() > MAX_SEGMENT_LEN }
EOF
  cat > "$tmp/good_v.rs" <<'EOF'
const MAX_SEGMENT_LEN: usize = 255;
const MAX_REL_PATH_BYTES: usize = 240;
fn v(rel: &str) -> bool { rel.len() > MAX_REL_PATH_BYTES }
EOF
  # X 反例 / 正例：onDestroy 置 sendAborted
  cat > "$tmp/bad_x.java" <<'EOF'
public void onDestroy() {
    sendAborted = true;
}
EOF
  cat > "$tmp/good_x.java" <<'EOF'
public void onDestroy() {
    uiTick.removeCallbacksAndMessages(null);
}
EOF
  # Y 反例 / 正例：file:// 分支未排除私有目录
  cat > "$tmp/bad_y.java" <<'EOF'
if ("file".equals(uri.getScheme())) {
    String p = uri.getPath();
    return readable(p) ? p : null;
}
EOF
  cat > "$tmp/good_y.java" <<'EOF'
if ("file".equals(uri.getScheme())) {
    String p = uri.getPath();
    if (isWithin(p, ctx.getFilesDir().getAbsolutePath())) return null;
    return readable(p) ? p : null;
}
EOF
  # Z 反例 / 正例：markSeen 未撤销
  cat > "$tmp/bad_z.java" <<'EOF'
if (!markSeen(key)) return;
send(ctx, file);
EOF
  cat > "$tmp/good_z.java" <<'EOF'
if (!markSeen(key)) return;
if (!send(ctx, file)) unmarkSeen(key);
EOF

  local out rc=0
  out=$(check_win_readonly_handle "$tmp/bad_a.rs"); [ -n "$out" ] || { echo "SELFTEST FAIL A(bad) 未命中"; rc=1; }
  out=$(check_win_readonly_handle "$tmp/good_a.rs"); [ -z "$out" ] || { echo "SELFTEST FAIL A(good) 误报"; rc=1; }
  out=$(check_toml_escaped_path "$tmp/bad_b.rs"); [ -n "$out" ] || { echo "SELFTEST FAIL B(bad) 未命中"; rc=1; }
  out=$(check_toml_escaped_path "$tmp/good_b.rs"); [ -z "$out" ] || { echo "SELFTEST FAIL B(good) 误报"; rc=1; }
  out=$(check_single_address_only "$tmp/bad_c.rs"); [ -n "$out" ] || { echo "SELFTEST FAIL C(bad) 未命中"; rc=1; }
  out=$(check_single_address_only "$tmp/good_c.rs"); [ -z "$out" ] || { echo "SELFTEST FAIL C(good) 误报"; rc=1; }
  out=$(check_lock_poison_as_busy "$tmp/bad_e.rs"); [ -n "$out" ] || { echo "SELFTEST FAIL E(bad) 未命中"; rc=1; }
  out=$(check_lock_poison_as_busy "$tmp/good_e1.rs"); [ -z "$out" ] || { echo "SELFTEST FAIL E(good1) 误报"; rc=1; }
  out=$(check_lock_poison_as_busy "$tmp/good_e2.rs"); [ -z "$out" ] || { echo "SELFTEST FAIL E(good2) 误报"; rc=1; }
  out=$(check_shell_call_before_def "$tmp/bad_f.sh"); [ -n "$out" ] || { echo "SELFTEST FAIL F(bad) 未命中"; rc=1; }
  out=$(check_shell_call_before_def "$tmp/good_f.sh"); [ -z "$out" ] || { echo "SELFTEST FAIL F(good) 误报"; rc=1; }
  out=$(check_rate_key_includes_port "$tmp/bad_g.rs"); [ -n "$out" ] || { echo "SELFTEST FAIL G(bad) 未命中"; rc=1; }
  out=$(check_rate_key_includes_port "$tmp/good_g.rs"); [ -z "$out" ] || { echo "SELFTEST FAIL G(good) 误报"; rc=1; }
  out=$(check_throttle_after_compare "$tmp/bad_h.rs"); [ -n "$out" ] || { echo "SELFTEST FAIL H(bad) 未命中"; rc=1; }
  out=$(check_throttle_after_compare "$tmp/good_h.rs"); [ -z "$out" ] || { echo "SELFTEST FAIL H(good) 误报"; rc=1; }
  out=$(check_lossy_len_as_offset "$tmp/bad_i.rs"); [ -n "$out" ] || { echo "SELFTEST FAIL I(bad) 未命中"; rc=1; }
  out=$(check_lossy_len_as_offset "$tmp/good_i.rs"); [ -z "$out" ] || { echo "SELFTEST FAIL I(good) 误报"; rc=1; }
  out=$(check_truncation_only_shrink "$tmp/bad_j.rs"); [ -n "$out" ] || { echo "SELFTEST FAIL J(bad) 未命中"; rc=1; }
  out=$(check_truncation_only_shrink "$tmp/good_j.rs"); [ -z "$out" ] || { echo "SELFTEST FAIL J(good) 误报"; rc=1; }
  out=$(check_hash_cache_forced "$tmp/bad_k.sh"); [ -n "$out" ] || { echo "SELFTEST FAIL K(bad) 未命中"; rc=1; }
  out=$(check_hash_cache_forced "$tmp/good_k.sh"); [ -z "$out" ] || { echo "SELFTEST FAIL K(good) 误报"; rc=1; }
  out=$(check_read_timeout_none "$tmp/bad_l.rs"); [ -n "$out" ] || { echo "SELFTEST FAIL L(bad) 未命中"; rc=1; }
  out=$(check_read_timeout_none "$tmp/good_l.rs"); [ -z "$out" ] || { echo "SELFTEST FAIL L(good) 误报"; rc=1; }
  out=$(check_cookie_flags "$tmp/bad_m.rs"); [ -n "$out" ] || { echo "SELFTEST FAIL M(bad) 未命中"; rc=1; }
  out=$(check_cookie_flags "$tmp/good_m.rs"); [ -z "$out" ] || { echo "SELFTEST FAIL M(good) 误报"; rc=1; }
  out=$(check_gate_tmp_log "$tmp/bad_n.sh"); [ -n "$out" ] || { echo "SELFTEST FAIL N(bad) 未命中"; rc=1; }
  out=$(check_gate_tmp_log "$tmp/good_n.sh"); [ -z "$out" ] || { echo "SELFTEST FAIL N(good) 误报"; rc=1; }
  out=$(check_i64_time_add "$tmp/bad_o.rs"); [ -n "$out" ] || { echo "SELFTEST FAIL O(bad) 未命中"; rc=1; }
  out=$(check_i64_time_add "$tmp/good_o.rs"); [ -z "$out" ] || { echo "SELFTEST FAIL O(good) 误报"; rc=1; }
  out=$(check_partial_env_parse "$tmp/bad_p.rs"); [ -n "$out" ] || { echo "SELFTEST FAIL P(bad) 未命中"; rc=1; }
  out=$(check_partial_env_parse "$tmp/good_p.rs"); [ -z "$out" ] || { echo "SELFTEST FAIL P(good) 误报"; rc=1; }
  out=$(check_ps_skip_exit "$tmp/bad_q.ps1"); [ -n "$out" ] || { echo "SELFTEST FAIL Q(bad) 未命中"; rc=1; }
  out=$(check_ps_skip_exit "$tmp/good_q.ps1"); [ -z "$out" ] || { echo "SELFTEST FAIL Q(good) 误报"; rc=1; }
  out=$(check_url_substring_match "$tmp/bad_r.rs"); [ -n "$out" ] || { echo "SELFTEST FAIL R(bad) 未命中"; rc=1; }
  out=$(check_url_substring_match "$tmp/good_r.rs"); [ -z "$out" ] || { echo "SELFTEST FAIL R(good) 误报"; rc=1; }
  out=$(check_untrusted_time_add "$tmp/bad_s.rs"); [ -n "$out" ] || { echo "SELFTEST FAIL S(bad) 未命中"; rc=1; }
  out=$(check_untrusted_time_add "$tmp/good_s.rs"); [ -z "$out" ] || { echo "SELFTEST FAIL S(good) 误报"; rc=1; }
  out=$(check_panic_hook_exitcode "$tmp/bad_t.rs"); [ -n "$out" ] || { echo "SELFTEST FAIL T(bad) 未命中"; rc=1; }
  out=$(check_panic_hook_exitcode "$tmp/good_t.rs"); [ -z "$out" ] || { echo "SELFTEST FAIL T(good) 误报"; rc=1; }
  cp "$tmp/bad_u.rs" "$tmp/bad_u_diag.rs"; cp "$tmp/good_u.rs" "$tmp/good_u_diag.rs"
  out=$(check_diag_peer_id_leak "$tmp/bad_u_diag.rs"); [ -n "$out" ] || { echo "SELFTEST FAIL U(bad) 未命中"; rc=1; }
  out=$(check_diag_peer_id_leak "$tmp/good_u_diag.rs"); [ -z "$out" ] || { echo "SELFTEST FAIL U(good) 误报"; rc=1; }
  out=$(check_no_path_total_limit "$tmp/bad_v.rs"); [ -n "$out" ] || { echo "SELFTEST FAIL V(bad) 未命中"; rc=1; }
  out=$(check_no_path_total_limit "$tmp/good_v.rs"); [ -z "$out" ] || { echo "SELFTEST FAIL V(good) 误报"; rc=1; }
  out=$(check_ondestroy_abort "$tmp/bad_x.java"); [ -n "$out" ] || { echo "SELFTEST FAIL X(bad) 未命中"; rc=1; }
  out=$(check_ondestroy_abort "$tmp/good_x.java"); [ -z "$out" ] || { echo "SELFTEST FAIL X(good) 误报"; rc=1; }
  out=$(check_file_uri_private "$tmp/bad_y.java"); [ -n "$out" ] || { echo "SELFTEST FAIL Y(bad) 未命中"; rc=1; }
  out=$(check_file_uri_private "$tmp/good_y.java"); [ -z "$out" ] || { echo "SELFTEST FAIL Y(good) 误报"; rc=1; }
  out=$(check_screenshot_seen "$tmp/bad_z.java"); [ -n "$out" ] || { echo "SELFTEST FAIL Z(bad) 未命中"; rc=1; }
  out=$(check_screenshot_seen "$tmp/good_z.java"); [ -z "$out" ] || { echo "SELFTEST FAIL Z(good) 误报"; rc=1; }
  out=$(check_private_keys_no_history); [ -z "$out" ] || { echo "SELFTEST FAIL AA(当前仓库) 误报"; rc=1; }
  # AC 反例 / 正例：setup 代理头防护
  cat > "$tmp/bad_ac.rs" <<'EOF'
fn handle_setup(peer: Option<SocketAddr>) { if !peer.is_some_and(peer_is_local) { return; } }
EOF
  cat > "$tmp/good_ac.rs" <<'EOF'
fn handle_setup(peer: Option<SocketAddr>, h: &Headers) {
    if h.contains("x-forwarded-for") { return; }
    if !peer.is_some_and(peer_is_local) { return; }
}
EOF
  out=$(check_setup_no_proxy_guard "$tmp/bad_ac.rs"); [ -n "$out" ] || { echo "SELFTEST FAIL AC(bad) 未命中"; rc=1; }
  out=$(check_setup_no_proxy_guard "$tmp/good_ac.rs"); [ -z "$out" ] || { echo "SELFTEST FAIL AC(good) 误报"; rc=1; }
  cat > "$tmp/bad_ad.java" <<'EOF'
OpsLog.append(ctx, "失败");
EOF
  cat > "$tmp/good_ad.java" <<'EOF'
OpsLog.append(ctx, "失败", null);
OpsLog.append(ctx, "完成", e);
EOF
  out=$(check_opslog_arity "$tmp/bad_ad.java"); [ -n "$out" ] || { echo "SELFTEST FAIL AD(bad) 未命中"; rc=1; }
  out=$(check_opslog_arity "$tmp/good_ad.java"); [ -z "$out" ] || { echo "SELFTEST FAIL AD(good) 误报"; rc=1; }
  [ "$rc" -eq 0 ] && echo "SELFTEST PASS"
  return "$rc"
}

if [ "${1:-}" = "--self-test" ]; then
  self_test
  exit $?
fi

scan_repo
exit $?
