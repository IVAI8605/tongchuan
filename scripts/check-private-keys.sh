#!/usr/bin/env bash
# 私钥入库检测：文本 PEM + 二进制 DER（PKCS#8 / SEC1 EC）两种形态。
# 为什么单独写：git grep 只按文本看，DER 私钥里没有任何 "PRIVATE KEY" 字样。
# 2026-12-01 才发现 identity.key（138 字节 PKCS#8）在公开历史里躺了半个月，
# 原门禁的文本 grep 完全没拦住，所以这里按「索引里的 blob」逐个体检。
#
# 用法：bash scripts/check-private-keys.sh              # 扫描当前仓库（0 = 干净）
#       bash scripts/check-private-keys.sh --self-test  # 自测（造样本验证能识别、不误报）
set -uo pipefail
cd "$(dirname "$0")/.."

# DER 私钥的共同开头：SEQUENCE(len) 后紧跟版本 INTEGER，再跟算法 SEQUENCE。
#   PKCS#8: 30 .. 02 01 00 30 .. 06 ..  <算法 OID>
#   SEC1  : 30 .. 02 01 01 04 ..        （EC 裸私钥）
# 证书虽然也以 30 开头，但长度后面直接是另一个 30，不会命中 020100/020101 这段。
KEY_OIDS='06032b6570|06092a864886f70d010101|06072a8648ce3d0201|06082a8648ce3d030107'

# PEM 头拼两段写，避免检测脚本自己的源码被下面的扫描命中（自报家门）
PEM_RE='-----BEGIN [A-Z0-9 ]*PRIVATE'" KEY-----"

# 检查一批「oid<TAB>label」，命中时打印 label。索引与历史共用同一套判定。
scan_oids() {
  while IFS=$'\t' read -r oid label; do
    [ -n "$oid" ] || continue
    # 不再按大小跳过：私钥可能被塞进更大的 fixture/合并 PEM/JSON 备份里，
    # 之前 64 KiB 的门槛是个稳定的漏报面。
    if git cat-file blob "$oid" 2>/dev/null | grep -aqE -- "$PEM_RE"; then
      echo "PEM  $label"
      continue
    fi
    hex=$(git cat-file blob "$oid" 2>/dev/null | od -An -v -tx1 | tr -d ' \n')
    case "$hex" in
      30*)
        if printf '%s' "$hex" | grep -qE "^30([0-9a-f]{2}|81[0-9a-f]{2}|82[0-9a-f]{4})(02010030|02010104)" \
          && printf '%s' "$hex" | grep -qE "$KEY_OIDS"; then
          echo "DER  $label"
        # PKCS#1（openssl rsa -outform DER）：30 .. 02 01 00 02 82 ..，没有算法 OID，
        # 之前既不匹配算法段也被 OID 检查挡掉，二进制 RSA 私钥完全漏报。
        elif printf '%s' "$hex" | grep -qE "^30[0-9a-f]{6}0201000282"; then
          echo "DER(PKCS#1)  $label"
        fi
        ;;
    esac
  done
}

scan() {
  # 第一遍：当前索引（ls-files -s 的每行是「模式 oid 阶段<TAB>路径」）
  git ls-files -s | while read -r mode oid _stage path; do
    [ "$mode" = "120000" ] && continue          # 符号链接只看目标字符串，不是私钥本体
    printf '%s\t%s\n' "$oid" "$path"
  done | scan_oids

  # 第二遍：全部历史 blob（动机正是「私钥在历史里躺了半个月」）。
  # 按 oid 去重，只扫当前索引里没有的历史 blob（索引的已带路径名，报出来更好定位）。
  local indexed_file
  indexed_file="$(mktemp "${TMPDIR:-/tmp}"/tc-indexed.XXXXXX)"
  git ls-files -s | awk '{print $2}' | sort -u > "$indexed_file"
  # 排除本检测脚本自己的历史版本：它们在自测样本里拼了 PEM 标记（含示例私钥），
  # 不是真私钥；当前版本已用两段拼接避免自报，但历史 blob 仍会被查出来。
  local self_paths
  self_paths="$(mktemp "${TMPDIR:-/tmp}"/tc-selfpaths.XXXXXX)"
  git rev-list --objects --all 2>/dev/null \
    | awk '$2=="scripts/check-private-keys.sh"{print $1}' | sort -u > "$self_paths"
  git rev-list --objects --all 2>/dev/null | awk '{print $1}' | sort -u \
    | { grep -Fxv -f "$indexed_file" || true; } \
    | { grep -Fxv -f "$self_paths" || true; } \
    | while read -r oid; do printf '%s\thistory blob %s\n' "$oid" "${oid:0:12}"; done \
    | scan_oids
  rm -f "$self_paths"
  rm -f "$indexed_file"
}

self_test() {
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  git -C "$tmp" init -q
  # 1) PEM 文本私钥（标记同样拼两段，别让脚本自己中招）
  printf '%s\n' '-----BEGIN PRIVATE '"KEY-----" 'AAAA' '-----END PRIVATE KEY-----' > "$tmp/fake-pem.txt"
  # 2) 合成的 Ed25519 PKCS#8 结构（没有真密钥，只验证识别逻辑）
  printf '\x30\x2e\x02\x01\x00\x30\x05\x06\x03\x2b\x65\x70\x04\x22\x04\x20' > "$tmp/key.der"
  printf '\x00%.0s' $(seq 1 32) >> "$tmp/key.der"
  # 3) 证书形态：30 82 .. 后面直接是 30 82 ..，不应被当成私钥
  printf '\x30\x82\x00\x10\x30\x82\x00\x08\x06\x03\x2b\x65\x70' > "$tmp/cert.der"
  printf '文档里可以提 private key 这几个字，不该报\n' > "$tmp/notes.txt"
  git -C "$tmp" add -A >/dev/null 2>&1
  git -C "$tmp" -c user.email=t@t -c user.name=t commit -qm init
  # 4) 历史泄露场景：提交后从索引删除的 PEM 私钥，旧 scan 只看 ls-files 会漏掉
  printf '%s\n' '-----BEGIN PRIVATE '"KEY-----" 'HISTORY' '-----END PRIVATE KEY-----' > "$tmp/gone-pem.txt"
  git -C "$tmp" add -A >/dev/null 2>&1
  git -C "$tmp" -c user.email=t@t -c user.name=t commit -qm addkey
  git -C "$tmp" rm -q gone-pem.txt
  git -C "$tmp" -c user.email=t@t -c user.name=t commit -qm removekey
  hits=$(cd "$tmp" && scan)
  printf '%s\n' "$hits"
  if printf '%s' "$hits" | grep -q 'key.der' \
    && printf '%s' "$hits" | grep -q 'fake-pem.txt' \
    && ! printf '%s' "$hits" | grep -q 'cert.der' \
    && ! printf '%s' "$hits" | grep -q 'notes.txt' \
    && printf '%s' "$hits" | grep -q 'history blob'; then
    echo "SELFTEST PASS"
    return 0
  fi
  echo "SELFTEST FAIL"
  return 1
}

if [ "${1:-}" = "--self-test" ]; then
  self_test
  exit $?
fi

# git 不可用或索引为空时必须 FAIL(2)，不能静默 PASS：
# 按 AGENTS 的打包流程把源码导出成构建副本（无 .git）时，git ls-files 直接失败，
# 循环一次都不执行 → hits 为空 → 打印「干净」。这个门禁正是为私钥泄露加的，
# 在最需要它的场景下失效最糟。
if ! git rev-parse --git-dir >/dev/null 2>&1; then
  echo "FAIL 不是 git 工作区，无法扫描私钥（构建副本请用完整仓库或先 git init 建索引）"
  exit 2
fi
if [ "$(git ls-files | wc -l | tr -d ' ')" = "0" ]; then
  echo "FAIL git 索引里没有任何文件，无法扫描私钥"
  exit 2
fi

hits=$(scan)
if [ -n "$hits" ]; then
  echo "$hits"
  exit 1
fi
exit 0
