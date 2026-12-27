# shellcheck shell=sh
# Installer for KernelSU Next / KernelSU / APatch / Magisk. Sourced by the manager, which
# provides $MODPATH, $ARCH, $API, ui_print, abort and set_perm.

SKIPUNZIP=0
DATA=/data/adb/recctl

ui_print "- RecCtl 低功耗录音 $(grep_prop version "$MODPATH/module.prop")"

[ "$ARCH" = "arm64" ] || abort "! 仅支持 arm64 设备（当前 $ARCH）"
[ "$API" -ge 31 ] || abort "! 需要 Android 12（API 31）及以上（当前 API $API）"

if [ "$KSU" = "true" ]; then
  ui_print "- KernelSU $KSU_VER ($KSU_VER_CODE)"
elif [ -n "$APATCH" ]; then
  ui_print "- APatch $APATCH_VER"
else
  ui_print "- Magisk $MAGISK_VER"
fi

set_perm_recursive "$MODPATH" 0 0 0755 0644
set_perm "$MODPATH/bin/recctl" 0 0 0755
[ -f "$MODPATH/lib/micbridge.dex" ] || abort "! 安装包缺少 lib/micbridge.dex"
for s in service.sh action.sh uninstall.sh; do
  [ -f "$MODPATH/$s" ] && set_perm "$MODPATH/$s" 0 0 0755
done

# the binary must run on this device before the module is enabled
VOUT="$MODPATH/.install-check"
if ! "$MODPATH/bin/recctl" version >"$VOUT" 2>&1; then
  while IFS= read -r l; do ui_print "  $l"; done <"$VOUT"
  rm -f "$VOUT"
  abort "! recctl 无法在此设备上运行"
fi
while IFS= read -r l; do ui_print "  $l"; done <"$VOUT"
grep -q "TEN VAD 不可用" "$VOUT" && ui_print "! TEN VAD 加载失败，将使用能量检测（录音不受影响）"
rm -f "$VOUT"

mkdir -p "$DATA"
chmod 0700 "$DATA"
if [ -f "$DATA/config.conf" ]; then
  ui_print "- 保留现有配置 $DATA/config.conf"
else
  ui_print "- 首次启动时生成默认配置 $DATA/config.conf"
fi

if [ -S /dev/recctl/sock ]; then
  ui_print "- 旧版守护进程仍在运行：完整重启后切换到新版本"
  ui_print "  （软重启不会结束它；不重启的话，在 Assistant 点一下麦克风断流"
  ui_print "    或执行 recctl restart，空闲时会自动换成新版）"
fi

ui_print " "
ui_print "  用法（root shell）："
ui_print "    /data/adb/modules/recctl/bin/recctl start | stop | status"
ui_print "    /data/adb/modules/recctl/bin/recctl mic on | off | status   （麦克风断流）"
ui_print "  KernelSU 管理器里本模块的「执行」按钮 = 开始/停止"
ui_print "  麦克风断流：Assistant 的「隐私」磁贴，或上面的 mic 命令；"
ui_print "    通话、微信/QQ 通话、语音输入法、助手听写自动放行"
ui_print "  录音保存在 /sdcard/Recordings/RecCtl/日期/"
ui_print "  重启后生效"
