#!/system/bin/sh
# Removes the daemon's state. Recordings (default /sdcard/Recordings/RecCtl) are the user's
# files and are kept.
MODDIR=${0%/*}
"$MODDIR/bin/recctl" quit >/dev/null 2>&1
rm -rf /data/adb/recctl /dev/recctl
