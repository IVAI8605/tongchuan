#!/usr/bin/env bash
# 把「已经踩过的 bug 类型」固化成静态检查，防止同类写法再回来。
# 为什么静态查而不是只靠测试：
#   - 平台语义类 bug（Windows 只读句柄 fsync）在 Linux 门禁机上跑测试根本复现不了；
#   - 测试数据转义、地址只取第一条这类问题，正常路径测试也照样绿。
# 每类都带 --self-test：先造一个反例证明检测确实会报，再造一个正例证明不误报。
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

scan_repo() {
  local hits=""
  while IFS= read -r f; do
    hits+=$(check_win_readonly_handle "$f")
    hits+=$(check_toml_escaped_path "$f")
    hits+=$(check_single_address_only "$f")
  done < <(git ls-files '*.rs')
  # .ps1 里也会拼 TOML（verify.ps1 的 daemon 配置），双引号路径同样会踩转义坑
  while IFS= read -r f; do
    hits+=$(grep -nE 'destination[[:space:]]*=[[:space:]]*"' "$f" 2>/dev/null | sed "s|^|$f:|")
  done < <(git ls-files '*.ps1')
  [ -z "$hits" ] || { printf '%s\n' "$hits"; return 1; }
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

  local out rc=0
  out=$(check_win_readonly_handle "$tmp/bad_a.rs"); [ -n "$out" ] || { echo "SELFTEST FAIL A(bad) 未命中"; rc=1; }
  out=$(check_win_readonly_handle "$tmp/good_a.rs"); [ -z "$out" ] || { echo "SELFTEST FAIL A(good) 误报"; rc=1; }
  out=$(check_toml_escaped_path "$tmp/bad_b.rs"); [ -n "$out" ] || { echo "SELFTEST FAIL B(bad) 未命中"; rc=1; }
  out=$(check_toml_escaped_path "$tmp/good_b.rs"); [ -z "$out" ] || { echo "SELFTEST FAIL B(good) 误报"; rc=1; }
  out=$(check_single_address_only "$tmp/bad_c.rs"); [ -n "$out" ] || { echo "SELFTEST FAIL C(bad) 未命中"; rc=1; }
  out=$(check_single_address_only "$tmp/good_c.rs"); [ -z "$out" ] || { echo "SELFTEST FAIL C(good) 误报"; rc=1; }
  [ "$rc" -eq 0 ] && echo "SELFTEST PASS"
  return "$rc"
}

if [ "${1:-}" = "--self-test" ]; then
  self_test
  exit $?
fi

scan_repo
exit $?
