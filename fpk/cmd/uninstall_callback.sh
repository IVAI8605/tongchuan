#!/bin/bash
# 卸载后：不清任何数据目录（本就没有删除动作），只提示备份位置与恢复方法。
# 注意：飞牛平台自身可能在卸载时删掉 @appdata，所以真正的备份已由 uninstall_init.sh 做到 @appshare。
set -u
APP_NAME="${TRIM_APPNAME:-tongchuan}"
SHARE_BASE="${TRIM_DATA_SHARE_PATHS:-/vol1/@appshare/${APP_NAME}}"
SHARE_BASE="${SHARE_BASE%%:*}"
[ -n "${SHARE_BASE}" ] || SHARE_BASE="/vol1/@appshare/${APP_NAME}"
echo "tongchuan uninstalled. 身份/配置/队列的备份在 ${SHARE_BASE}/卸载备份-*/ （重装后拷回 ${TRIM_PKGVAR:-/vol1/@appdata/${APP_NAME}} 即可延续原指纹）"
exit 0
