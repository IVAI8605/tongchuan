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
# 构建缓存不放 /vol1（SSD 系统分区）：统一落 /vol5 的 _devcache，与 PartZ 等项目的约定一致。
# 可用 DEV_CACHE 覆盖；目录不存在时退回项目内 cache/tmp（保证脚本仍能跑）。
DEV_CACHE="${DEV_CACHE:-/vol5/1000/10.8T-5/_devcache/tongchuan}"
if [ -d "$DEV_CACHE" ]; then
  export TMPDIR="${TMPDIR:-$DEV_CACHE/tmp}"
else
  export TMPDIR="${TMPDIR:-$(pwd)/cache/tmp}"
fi
mkdir -p "$TMPDIR"

echo "== 1/7 格式（cargo fmt --check）=="
if cargo fmt --all -- --check >"$TMPDIR"/tc_fmt.$$ 2>&1; then ok fmt; else bad fmt; sed -n '1,40p' "$TMPDIR"/tc_fmt.$$; fi
rm -f "$TMPDIR"/tc_fmt.$$

echo "== 2/7 Clippy（生产代码 -D warnings）=="
if cargo clippy --workspace --lib --bins --all-features -- -D warnings >"$TMPDIR"/tc_clippy.$$ 2>&1; then
  ok clippy
else bad clippy; grep -E "^error|^warning: " "$TMPDIR"/tc_clippy.$$ | head -40; fi
rm -f "$TMPDIR"/tc_clippy.$$

echo "== 3/7 单元 + 端到端测试 =="
if cargo test --workspace >"$TMPDIR"/tc_test.$$ 2>&1; then
  ok "test（$(grep -c 'test result: ok' "$TMPDIR"/tc_test.$$) 组）"
else bad test; grep -E "FAILED|panicked|error\[|test result: FAILED" "$TMPDIR"/tc_test.$$ | head -30; fi
rm -f "$TMPDIR"/tc_test.$$

echo "== 4/7 禁吞错 / 禁锁中毒 expect =="
# 4a. 锁中毒 expect（跨线程 panic 会 abort 整个进程）——必须是 unwrap_or_else(into_inner) 或显式处理
poison=$(grep -rn --include=*.rs -E '\.expect\("[a-z_ ]*poisoned"\)' crates src 2>/dev/null || true)
if [ -z "$poison" ]; then ok "no poisoned-expect"; else bad "poisoned-expect"; echo "$poison" | head -20; fi
# 4b. 未实现标记不许进主干
todo=$(grep -rn --include=*.rs -E '\b(todo!|unimplemented!)\s*\(' crates src 2>/dev/null || true)
if [ -z "$todo" ]; then ok "no todo!/unimplemented!"; else bad "todo! present"; echo "$todo" | head -20; fi

echo "== 4c/7 JNI 导出 <-> Java 声明 一致性 =="
# 历史坑：Rust 导出了 validateConfig 但 TcNative.java 没声明（多余导出，不报错但没人用）；
# 反过来 Java 声明了 Rust 没导出才是致命的（UnsatisfiedLinkError）。两个方向都查。
jni_rs=crates/tc-jni/src/lib.rs
jni_java=android/app/src/main/java/com/tongchuan/TcNative.java
if [ -f "$jni_rs" ] && [ -f "$jni_java" ]; then
  # Rust 侧：Java_com_tongchuan_TcNative_<name>，只取真正导出（有 #[no_mangle] 且非 _inner）。
  # 不用 grep -B1：一旦在属性和 fn 之间插入 #[allow(...)] 或注释就会假 FAIL。
  awk '
    /#\[no_mangle\]/ { attr=NR }
    /^pub extern "system" fn Java_com_tongchuan_TcNative_/ {
      if (NR-attr <= 3 && attr>0) {
        line=$0; sub(/^pub extern "system" fn /,"",line); sub(/\(.*/,"",line)
        sub(/<.*/,"",line)   # 去掉生命周期参数
        print line
      }
      attr=0
    }
  ' "$jni_rs" | sed 's/Java_com_tongchuan_TcNative_//' | sort -u > "$TMPDIR"/tc_jni_rs.$$
  # Java 侧：native 方法声明
  grep -oE '\bnative\b[^;]*\b([A-Za-z0-9_]+)\s*\(' "$jni_java" \
    | grep -oE '[A-Za-z0-9_]+\s*\($' | tr -d ' (' | sort -u > "$TMPDIR"/tc_jni_java.$$
  missing=$(comm -13 "$TMPDIR"/tc_jni_rs.$$ "$TMPDIR"/tc_jni_java.$$ || true)
  if [ -n "$missing" ]; then
    bad "Java 声明了但 Rust 未导出（会 UnsatisfiedLinkError）"; echo "$missing"
  else
    extra=$(comm -23 "$TMPDIR"/tc_jni_rs.$$ "$TMPDIR"/tc_jni_java.$$ || true)
    if [ -n "$extra" ]; then
      # 多余导出只是冗余，给提示不判失败
      echo "NOTE  多余导出（Java 未声明，不报错）：$(echo $extra)"
    fi
    ok "JNI 导出与 Java 声明一致"
  fi
  rm -f "$TMPDIR"/tc_jni_rs.$$ "$TMPDIR"/tc_jni_java.$$
else
  echo "SKIP  JNI 一致性（找不到 $jni_rs 或 $jni_java）"
fi

echo "== 4d/7 回归类型静态检查（23 类）=="
# A–E：只读句柄写权限、TOML 转义路径、域名只取第一条地址、try_lock 中毒当忙、安卓单测。
# F–M（2026-12-03 全项目巡检七轮补充）：shell 函数先调用后定义、限流 key 含端口、
# 配对码比较早于限速、lossy 长度当偏移、截断只判变短、hash_cache 强开、
# 数据连接读超时 None、Cookie 缺 HttpOnly/SameSite。
# 脚本自带 --self-test（每类一个反例 + 一个正例），先证明检测有效、不误报，再扫仓库。
if bash scripts/check-regression-types.sh >"$TMPDIR"/tc_reg.$$ 2>&1; then
  if bash scripts/check-regression-types.sh --self-test >"$TMPDIR"/tc_reg_self.$$ 2>&1; then
    ok "23 类静态回归检查（含每类自测）"
  else
    bad "静态回归检查自测失败"; sed -n '1,20p' "$TMPDIR"/tc_reg_self.$$
  fi
else
  bad "静态回归检查命中"; sed -n '1,30p' "$TMPDIR"/tc_reg.$$
fi
rm -f "$TMPDIR"/tc_reg.$$ "$TMPDIR"/tc_reg_self.$$

echo "== 4e/7 安卓构建必须带 JVM 单测 =="
# 2026-12-02：Updater/DeviceName/TcController/OpsLog 四组单测早就写在 app/src/test，
# 但 build-apk.ps1 只跑 assembleRelease，从来没有执行过——等于没有门禁。
# 这里静态确认构建脚本仍然把 testDebugUnitTest 排进同一次 Gradle 调用。
apk_script=scripts/android/build-apk.ps1
if [ -f "$apk_script" ]; then
  missing=""
  grep -q 'testDebugUnitTest' "$apk_script" || missing="$missing testDebugUnitTest"
  grep -q 'local-build-dir.gradle' "$apk_script" || missing="$missing local-build-dir.gradle"
  if [ -n "$missing" ]; then
    bad "build-apk.ps1 缺少：$missing"
  else
    ok "安卓构建带 JVM 单测 + 本地 buildDir"
  fi
else
  echo "SKIP  安卓构建脚本不存在"
fi

echo "== 4f/7 安卓老系统发送权限链 =="
# 2026-12-03 真机踩到：Android 8.1 上「选好文件 → 开始发送 → 两个目标同时报连接中断」，
# 原始提示 Permission denied (os error 13)。根因是 API 26–32 没有「所有文件访问」，
# 而应用从没申请过 READ_EXTERNAL_STORAGE，Rust 按真实路径开文件一律 EACCES。
# 三道防线任一丢失都会复发，所以全部静态盯着：清单声明、运行时申请、选择阶段可读性兜底。
mf=android/app/src/main/AndroidManifest.xml
ctrl=android/app/src/main/java/com/tongchuan/TcController.java
dest=android/app/src/main/java/com/tongchuan/Dest.java
miss=""
grep -q 'android.permission.READ_EXTERNAL_STORAGE' "$mf" 2>/dev/null || miss="$miss 清单声明"
grep -q 'ensureStorageReadPermission' "$ctrl" 2>/dev/null || miss="$miss 运行时申请"
grep -q 'READ_EXTERNAL_STORAGE' "$ctrl" 2>/dev/null || miss="$miss 权限名"
grep -q 'canRead()' "$dest" 2>/dev/null || miss="$miss 可读性兜底"
if [ -z "$miss" ]; then
  ok "老系统发送权限链完整（清单 + 运行时申请 + 可读性兜底）"
else
  bad "安卓发送权限链缺失：$miss"
fi

echo "== 5/7 明文密钥 / 私钥不进库 =="
# 2026-12-01：原实现只 grep 文本 PEM，漏掉了 DER 形式的 identity.key（二进制里没有
# "PRIVATE KEY" 字样）。现在按索引 blob 逐个查 PEM + DER，并跑一次自测防止检测本身失效。
if bash scripts/check-private-keys.sh >"$TMPDIR"/tc_keys.$$ 2>&1; then
  if bash scripts/check-private-keys.sh --self-test >"$TMPDIR"/tc_keys_self.$$ 2>&1; then
    ok "no private key in tree（PEM + DER）"
  else
    bad "私钥检测自测失败"; sed -n '1,20p' "$TMPDIR"/tc_keys_self.$$
  fi
else
  bad "private key blob"; sed -n '1,20p' "$TMPDIR"/tc_keys.$$
fi
rm -f "$TMPDIR"/tc_keys.$$ "$TMPDIR"/tc_keys_self.$$

echo "== 6/7 安卓 release 包不得带调试后门 =="
# MainActivity 是 exported（分享入口需要），任何「由 Intent 触发、能读私有目录/能外送文件」
# 的调试通路都会变成后门：一条 adb am start 就能把 identity.key 发走（v1.6.2 实测复现过）。
# 所以这里按「关键词」硬拦，不允许再出现这类入口。
# git 不可用/索引为空时不能静默 PASS：那等于一条都没扫。
if ! git rev-parse --git-dir >/dev/null 2>&1 || [ "$(git ls-files 'android/app/src/main' | wc -l | tr -d ' ')" = "0" ]; then
  bad "不是 git 工作区或索引里没有安卓源码，后门检查无法执行"
else
  # 先单独判 git grep 的退出码：0=有命中 / 1=没命中 / 其它=执行失败。
  # 直接 `| grep -v ... || true` 会把 git grep 自身的错误也吞成「没命中」。
  if git grep -qE 'tc_cmd|maybeRunProbe|TONGCHUAN-PROBE' -- 'android/app/src/main' 2>/dev/null; then
    backdoor=$(git grep -nE 'tc_cmd|maybeRunProbe|TONGCHUAN-PROBE' -- 'android/app/src/main' 2>/dev/null \
      | grep -v '^.*:[0-9]*: *//' || true)
    if [ -z "$backdoor" ]; then
      ok "no intent-triggered debug backdoor"
    else
      bad "发现 Intent 触发的调试后门（会把私有目录外送，必须删除）"
      echo "$backdoor" | head -10
    fi
  else
    rc=$?
    if [ "${rc}" -eq 1 ]; then
      ok "no intent-triggered debug backdoor"
    else
      bad "git grep 执行失败（退出码 ${rc}），后门检查无法执行"
    fi
  fi
fi

echo "== 7/7 fpk 打包自洽（可选）=="
if [ "${SKIP_FPK:-0}" = "1" ]; then echo "SKIP  fpk (SKIP_FPK=1)";
elif command -v python3 >/dev/null 2>&1; then
  if python3 -c "import ast,sys; ast.parse(open('fpk/build-fpk.py',encoding='utf-8').read())" 2>/dev/null; then ok "fpk script parses"; else bad "fpk script syntax"; fi
else echo "SKIP  fpk (no python3)"; fi

echo "----------------------------------------"
if [ "$fail" -eq 0 ]; then echo "GATE PASS"; else echo "GATE FAIL"; fi
exit "$fail"
