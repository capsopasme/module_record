#!/usr/bin/env bash
# Builds the microphone bridge: target/micbridge.dex, run by recctl through app_process.
#   ANDROID_SDK_ROOT=<sdk with a platform and build-tools> scripts/build-bridge.sh
# Compiled against the newest installed android.jar (the bridge reaches the framework through
# reflection; android.jar only provides Binder, IBinder and friends), dexed by d8 for API 31+.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
SDK=${ANDROID_SDK_ROOT:-${ANDROID_HOME:-}}
: "${SDK:?set ANDROID_SDK_ROOT}"

JAR=$(ls -d "$SDK"/platforms/android-*/android.jar 2>/dev/null | sort -V | tail -1)
D8=$(ls -d "$SDK"/build-tools/*/d8 2>/dev/null | sort -V | tail -1)
[ -f "$JAR" ] || { echo "no platforms/android-*/android.jar in $SDK" >&2; exit 1; }
[ -x "$D8" ] || { echo "no build-tools/*/d8 in $SDK" >&2; exit 1; }
echo "android.jar: $JAR"
echo "d8: $D8"

WORK=$ROOT/target/bridge
rm -rf "$WORK"
mkdir -p "$WORK/classes"
find "$ROOT/bridge/src" -name '*.java' >"$WORK/sources"
javac --release 11 -Xlint:all,-options -Werror -encoding UTF-8 \
  -classpath "$JAR" -d "$WORK/classes" @"$WORK/sources"
(cd "$WORK/classes" && find . -name '*.class' | sort) >"$WORK/classlist"
(cd "$WORK/classes" && "$D8" --release --min-api 31 --lib "$JAR" --output "$WORK" $(cat "$WORK/classlist"))
mv "$WORK/classes.dex" "$ROOT/target/micbridge.dex"
ls -l "$ROOT/target/micbridge.dex"
