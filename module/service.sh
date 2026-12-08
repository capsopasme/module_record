#!/system/bin/sh
# Starts the recctl daemon after boot. It sleeps in poll() — no timers, no wake-ups — until
# Assistant, the CLI or the KernelSU action button asks it to record.
MODDIR=${0%/*}

i=0
until [ "$(getprop sys.boot_completed)" = "1" ]; do
  sleep 2
  i=$((i + 1))
  [ "$i" -ge 300 ] && break
done

exec "$MODDIR/bin/recctl" daemon
