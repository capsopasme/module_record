#!/system/bin/sh
# KernelSU / APatch / Magisk "action" button: start or stop recording.
MODDIR=${0%/*}
"$MODDIR/bin/recctl" toggle 2>&1
