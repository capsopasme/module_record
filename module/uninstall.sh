#!/system/bin/sh
# Removes the daemon's state. Recordings (default /sdcard/Recordings/RecCtl) are the user's
# files and are kept.
#
# The microphone cut-off leaves nothing behind in the framework (the mute and the lock end with
# the daemon, and a reboot resets both), except the AppOps it changed for voice wake-up apps and
# USB microphones. Those are put back here: at once when Android is running, otherwise (the
# usual case: the manager runs this early in the boot that removes the module, before
# system_server) by a one-shot boot script, because the module's files are gone by then.
MODDIR=${0%/*}
DATA=/data/adb/recctl
SNAP=$DATA/mic_appops

if [ "$(getprop sys.boot_completed)" = "1" ]; then
  "$MODDIR/bin/recctl" mic off >/dev/null 2>&1
  "$MODDIR/bin/recctl" quit >/dev/null 2>&1
  "$MODDIR/bin/recctl" mic restore-appops >/dev/null 2>&1
fi

if [ -s "$SNAP" ]; then
  S=/data/adb/service.d/recctl-restore-appops.sh
  mkdir -p /data/adb/service.d
  {
    echo '#!/system/bin/sh'
    echo '# One-shot, written by the RecCtl uninstaller: undoes its microphone cut-off AppOps changes.'
    echo 'i=0'
    echo 'until [ "$(getprop sys.boot_completed)" = "1" ] || [ "$i" -ge 300 ]; do sleep 2; i=$((i + 1)); done'
    while read -r tag user pkg op mode; do
      # snapshot lines: tag user package op mode — anything unexpected is skipped
      case "$user$pkg$op$mode" in *[!A-Za-z0-9._]*) continue ;; esac
      [ -n "$mode" ] || continue
      echo "cmd appops set --user $user $pkg $op $mode"
    done <"$SNAP"
    echo 'rm -f "$0"'
  } >"$S"
  chmod 0755 "$S"
fi

rm -rf "$DATA" /dev/recctl
