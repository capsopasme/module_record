#!/usr/bin/env bash
# Builds the flashable module zip: dist/recctl-v<version>.zip (+ .sha256).
#   ANDROID_NDK_HOME=<ndk r28c> ANDROID_SDK_ROOT=<sdk> scripts/build-android.sh
# The SDK (a platform + build-tools) builds the microphone bridge dex (scripts/build-bridge.sh).
# Expects scripts/fetch-deps.sh to have run. Installs the Rust target if rustup is present.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
DEPS=${DEPS:-$ROOT/deps}
API=${ANDROID_API:-31}
TARGET=aarch64-linux-android
: "${ANDROID_NDK_HOME:?set ANDROID_NDK_HOME to an NDK (r28c = 28.2.13676358)}"

TC=$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin
[ -x "$TC/clang" ] || { echo "no NDK toolchain in $TC" >&2; exit 1; }

command -v rustup >/dev/null && rustup target add "$TARGET" >/dev/null

[ -f "$DEPS/opus/build-android/libopus.a" ] || ANDROID_API=$API "$ROOT/scripts/build-opus.sh" android

export OPUS_LIB_DIR=$DEPS/opus/build-android
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER=$TC/${TARGET}${API}-clang
export CC_aarch64_linux_android=$TC/${TARGET}${API}-clang
export AR_aarch64_linux_android=$TC/llvm-ar
cargo build --manifest-path "$ROOT/Cargo.toml" --release --target "$TARGET"
"$ROOT/scripts/build-bridge.sh"

BIN=$ROOT/target/$TARGET/release/recctl
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -1)
IFS=. read -r MA MI PA <<<"$VERSION"
CODE=$((MA * 10000 + MI * 100 + PA))
# CI names the artifact after the version
[ -n "${GITHUB_ENV:-}" ] && echo "RECCTL_VERSION=$VERSION" >>"$GITHUB_ENV"

# every LOAD segment 16 KB aligned (Android 15+ 16 KB page devices)
if "$TC/llvm-readelf" -lW "$BIN" | awk '$1=="LOAD" && $NF!="0x4000" {bad=1} END {exit bad}'; then
  echo "ELF: LOAD segments 16 KB aligned"
else
  echo "ELF: a LOAD segment is not 16 KB aligned" >&2
  exit 1
fi

OUT=$ROOT/dist
STAGE=$OUT/module
rm -rf "$STAGE"
mkdir -p "$STAGE/bin" "$STAGE/lib" "$STAGE/licenses"
cp -r "$ROOT/module/." "$STAGE/"
cp "$BIN" "$STAGE/bin/recctl"
cp "$DEPS/ten-vad/lib/Android/arm64-v8a/libten_vad.so" "$STAGE/lib/"
cp "$ROOT/target/micbridge.dex" "$STAGE/lib/micbridge.dex"
cp "$ROOT/LICENSE" "$STAGE/licenses/recctl-LICENSE"
cp "$DEPS/opus/COPYING" "$STAGE/licenses/libopus-COPYING"
cp "$DEPS/ten-vad/LICENSE" "$STAGE/licenses/ten-vad-LICENSE"
cp "$DEPS/ten-vad/NOTICES" "$STAGE/licenses/ten-vad-NOTICES"
sed -i "s/^version=.*/version=v$VERSION/; s/^versionCode=.*/versionCode=$CODE/" "$STAGE/module.prop"
chmod 0755 "$STAGE/bin/recctl" "$STAGE"/*.sh "$STAGE/META-INF/com/google/android/update-binary"

ZIP=$OUT/recctl-v$VERSION.zip
rm -f "$ZIP"
(cd "$STAGE" && zip -qr9 -X "$ZIP" .)
(cd "$OUT" && sha256sum "$(basename "$ZIP")" >"$(basename "$ZIP").sha256")
# what KernelSU / Magisk read first: module.prop and customize.sh at the root of the zip
for f in module.prop customize.sh service.sh uninstall.sh bin/recctl lib/libten_vad.so lib/micbridge.dex; do
  unzip -l "$ZIP" "$f" >/dev/null || { echo "zip: $f missing at the root" >&2; exit 1; }
done
grep -qx 'id=recctl' "$STAGE/module.prop" || { echo "module.prop: id is not recctl" >&2; exit 1; }
ls -l "$ZIP" "$STAGE/bin/recctl" "$STAGE/lib/libten_vad.so" "$STAGE/lib/micbridge.dex"
cat "$ZIP.sha256"
