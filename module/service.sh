#!/system/bin/sh
# Starts and supervises the recctl daemon. It sleeps in poll() — no timers, no wake-ups — until
# Assistant, the CLI or the KernelSU action button asks it to record, and holds the microphone
# cut-off when that is on.
#
# Started at late_start service, not after boot_completed: with the cut-off on, the microphone is
# muted as soon as the audio service exists, before apps and voice services start. Recording
# itself still waits for boot to complete.
#
# Exit codes of `recctl daemon`: 0 = quit (or another daemon already runs) → stop here;
# 75 = restart requested → start again at once; anything else = crash → start again after 2 s,
# but give up after 3 crashes in a row that each came within 60 s of the start.
MODDIR=${0%/*}
export RECCTL_SUPERVISED=1

crashes=0
while :; do
  [ -f "$MODDIR/disable" ] || [ -f "$MODDIR/remove" ] && exit 0
  started=$(date +%s)
  "$MODDIR/bin/recctl" daemon
  rc=$?
  case $rc in
    0) exit 0 ;;
    75) crashes=0; continue ;;
  esac
  if [ $(($(date +%s) - started)) -lt 60 ]; then
    crashes=$((crashes + 1))
  else
    crashes=1
  fi
  if [ "$crashes" -ge 3 ]; then
    log -p e -t recctl "daemon exited with $rc 3 times in a row soon after starting; not restarting"
    exit 1
  fi
  log -p w -t recctl "daemon exited with $rc; restarting"
  sleep 2
done
