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

scan() {
  # ls-files -s 的每行是「模式 对象 阶段<TAB>路径」，阶段单独吃掉，路径保留空格
  git ls-files -s | while read -r mode oid _stage path; do
    [ "$mode" = "120000" ] && continue          # 符号链接只看目标字符串，不是私钥本体
    size=$(git cat-file -s "$oid" 2>/dev/null) || continue
    [ "$size" -le 65536 ] || continue           # 私钥都很小；大文件跳过，省得逐字节扫
    if git cat-file blob "$oid" | grep -aqE -- "$PEM_RE"; then
      echo "PEM  $path"
      continue
    fi
    hex=$(git cat-file blob "$oid" | od -An -v -tx1 | tr -d ' \n')
    case "$hex" in
      30*)
        if printf '%s' "$hex" | grep -qE "^30([0-9a-f]{2}|81[0-9a-f]{2}|82[0-9a-f]{4})(02010030|02010104)" \
          && printf '%s' "$hex" | grep -qE "$KEY_OIDS"; then
          echo "DER  $path"
        fi
        ;;
    esac
  done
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
  hits=$(cd "$tmp" && scan)
  printf '%s\n' "$hits"
  if printf '%s' "$hits" | grep -q 'key.der' \
    && printf '%s' "$hits" | grep -q 'fake-pem.txt' \
    && ! printf '%s' "$hits" | grep -q 'cert.der' \
    && ! printf '%s' "$hits" | grep -q 'notes.txt'; then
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

hits=$(scan)
if [ -n "$hits" ]; then
  echo "$hits"
  exit 1
fi
exit 0
