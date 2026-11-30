#!/usr/bin/env bash
# 通传质量门禁（本地与 CI 共用一份口径）。全部通过才 exit 0。
# 为什么要有它：开放式「再找一轮 bug」是无限尾巴，真正能收敛的是把类别固化成必过门禁。
# 这里按「类别」而不是「某次改动」把关，任何人提交都要过同一套闸。
#
# 用法：bash scripts/gate.sh            # 全量
#       SKIP_FPK=1 bash scripts/gate.sh # 跳过 fpk 打包（无 python/无 tc 时）
set -uo pipefail
cd "$(dirname "$0")/.."
fail=0
ok()   { echo "PASS  $*"; }
bad()  { echo "FAIL  $*"; fail=1; }

# 目标目录沿用 _tool，避免在含中文的项目名路径里跑 ring 的 ar
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$(cd ../.. && pwd)/_tool/build/tongchuan-target}"
export TMPDIR="${TMPDIR:-$(pwd)/cache/tmp}"
mkdir -p "$TMPDIR"

echo "== 1/6 格式（cargo fmt --check）=="
if cargo fmt --all -- --check >/tmp/tc_fmt.$$ 2>&1; then ok fmt; else bad fmt; sed -n '1,40p' /tmp/tc_fmt.$$; fi
rm -f /tmp/tc_fmt.$$

echo "== 2/6 Clippy（生产代码 -D warnings）=="
if cargo clippy --workspace --lib --bins --all-features -- -D warnings >/tmp/tc_clippy.$$ 2>&1; then
  ok clippy
else bad clippy; grep -E "^error|^warning: " /tmp/tc_clippy.$$ | head -40; fi
rm -f /tmp/tc_clippy.$$

echo "== 3/6 单元 + 端到端测试 =="
if cargo test --workspace >/tmp/tc_test.$$ 2>&1; then
  ok "test（$(grep -c 'test result: ok' /tmp/tc_test.$$) 组）"
else bad test; grep -E "FAILED|panicked|error\[|test result: FAILED" /tmp/tc_test.$$ | head -30; fi
rm -f /tmp/tc_test.$$

echo "== 4/6 禁吞错 / 禁锁中毒 expect =="
# 4a. 锁中毒 expect（跨线程 panic 会 abort 整个进程）——必须是 unwrap_or_else(into_inner) 或显式处理
poison=$(grep -rn --include=*.rs -E '\.expect\("[a-z_ ]*poisoned"\)' crates src 2>/dev/null || true)
if [ -z "$poison" ]; then ok "no poisoned-expect"; else bad "poisoned-expect"; echo "$poison" | head -20; fi
# 4b. 未实现标记不许进主干
todo=$(grep -rn --include=*.rs -E '\b(todo!|unimplemented!)\s*\(' crates src 2>/dev/null || true)
if [ -z "$todo" ]; then ok "no todo!/unimplemented!"; else bad "todo! present"; echo "$todo" | head -20; fi

echo "== 4c/6 JNI 导出 <-> Java 声明 一致性 =="
# 历史坑：Rust 导出了 validateConfig 但 TcNative.java 没声明（多余导出，不报错但没人用）；
# 反过来 Java 声明了 Rust 没导出才是致命的（UnsatisfiedLinkError）。两个方向都查。
jni_rs=crates/tc-jni/src/lib.rs
jni_java=android/app/src/main/java/com/tongchuan/TcNative.java
if [ -f "$jni_rs" ] && [ -f "$jni_java" ]; then
  # Rust 侧：Java_com_tongchuan_TcNative_<name>，只取真正导出（有 #[no_mangle] 且非 _inner）
  grep -B1 -E '^pub extern "system" fn Java_com_tongchuan_TcNative_' "$jni_rs" \
    | grep -A1 '#\[no_mangle\]' | grep -oE 'Java_com_tongchuan_TcNative_[A-Za-z0-9_]+' \
    | sed 's/Java_com_tongchuan_TcNative_//' | sort -u > /tmp/tc_jni_rs.$$
  # Java 侧：native 方法声明
  grep -oE '\bnative\b[^;]*\b([A-Za-z0-9_]+)\s*\(' "$jni_java" \
    | grep -oE '[A-Za-z0-9_]+\s*\($' | tr -d ' (' | sort -u > /tmp/tc_jni_java.$$
  missing=$(comm -13 /tmp/tc_jni_rs.$$ /tmp/tc_jni_java.$$ || true)
  if [ -n "$missing" ]; then
    bad "Java 声明了但 Rust 未导出（会 UnsatisfiedLinkError）"; echo "$missing"
  else
    extra=$(comm -23 /tmp/tc_jni_rs.$$ /tmp/tc_jni_java.$$ || true)
    if [ -n "$extra" ]; then
      # 多余导出只是冗余，给提示不判失败
      echo "NOTE  多余导出（Java 未声明，不报错）：$(echo $extra)"
    fi
    ok "JNI 导出与 Java 声明一致"
  fi
  rm -f /tmp/tc_jni_rs.$$ /tmp/tc_jni_java.$$
else
  echo "SKIP  JNI 一致性（找不到 $jni_rs 或 $jni_java）"
fi

echo "== 5/6 明文密钥 / 私钥不进库 =="
# 只查「会被提交」的源码/脚本/文档；_keys/、cache/、*.log 本身已在 .gitignore
leak=$(git grep -nE 'BEGIN (RSA |EC |OPENSSH )?PRIVATE KEY' -- ':!*.md' 2>/dev/null || true)
if [ -z "$leak" ]; then ok "no private key in tree"; else bad "private key blob"; echo "$leak" | head; fi

echo "== 6/6 fpk 打包自洽（可选）=="
if [ "${SKIP_FPK:-0}" = "1" ]; then echo "SKIP  fpk (SKIP_FPK=1)";
elif command -v python3 >/dev/null 2>&1; then
  if python3 -c "import ast,sys; ast.parse(open('fpk/build-fpk.py',encoding='utf-8').read())" 2>/dev/null; then ok "fpk script parses"; else bad "fpk script syntax"; fi
else echo "SKIP  fpk (no python3)"; fi

echo "----------------------------------------"
if [ "$fail" -eq 0 ]; then echo "GATE PASS"; else echo "GATE FAIL"; fi
exit "$fail"
