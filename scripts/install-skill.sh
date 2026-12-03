#!/usr/bin/env bash
# 把本仓库维护的 skill 同步到 DSH 技能目录（$DSH_HOME/skills/）。
# 技能由项目自身维护：改 skills/<name>/SKILL.md → 跑本脚本 → DSH 技能目录更新。
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
: "${DSH_HOME:?需要设置 DSH_HOME（例如 source env.sh 后再跑）}"
DEST="${DSH_HOME}/skills"

[ -d "$ROOT/skills" ] || { echo "仓库里没有 skills/ 目录"; exit 1; }

n=0
for src in "$ROOT"/skills/*/SKILL.md; do
  [ -e "$src" ] || continue
  name="$(basename "$(dirname "$src")")"
  mkdir -p "$DEST/$name"
  # 先备份目标再覆盖（规范：改动前备份）
  if [ -f "$DEST/$name/SKILL.md" ] && ! cmp -s "$src" "$DEST/$name/SKILL.md"; then
    cp -a "$DEST/$name/SKILL.md" "$DEST/$name/SKILL.md.bak-$(date +%Y%m%d-%H%M)"
    echo "  备份旧版 $name"
  fi
  cp -a "$src" "$DEST/$name/SKILL.md"
  echo "  同步 $name → $DEST/$name/SKILL.md"
  n=$((n+1))
done
echo "完成，共 $n 个技能"
