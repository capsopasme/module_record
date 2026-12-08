#!/usr/bin/env bash
# Builds a static, fixed-point libopus.
#   scripts/build-opus.sh host       → $DEPS/opus/build-host/libopus.a
#   scripts/build-opus.sh android    → $DEPS/opus/build-android/libopus.a (needs ANDROID_NDK_HOME)
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
DEPS=${DEPS:-$ROOT/deps}
SRC=$DEPS/opus
API=${ANDROID_API:-31}
MODE=${1:-host}

common=(
  -DCMAKE_BUILD_TYPE=Release
  -DCMAKE_POSITION_INDEPENDENT_CODE=ON
  -DOPUS_FIXED_POINT=ON          # integer math: the input is int16, cheaper on the A510 cores
  -DOPUS_BUILD_SHARED_LIBRARY=OFF
  -DOPUS_BUILD_TESTING=OFF
  -DOPUS_BUILD_PROGRAMS=OFF
  -DOPUS_DRED=OFF                # no neural redundancy / post-processing models
  -DOPUS_OSCE=OFF
  -DOPUS_INSTALL_PKG_CONFIG_MODULE=OFF
  -DOPUS_INSTALL_CMAKE_CONFIG_MODULE=OFF
)

case "$MODE" in
  host)
    cmake -S "$SRC" -B "$SRC/build-host" "${common[@]}"
    cmake --build "$SRC/build-host" -j"$(nproc)"
    ;;
  android)
    : "${ANDROID_NDK_HOME:?set ANDROID_NDK_HOME to an NDK (r28c = 28.2.13676358)}"
    # opus' CMake on aarch64 defines OPUS_ARM_MAY_HAVE_NEON / OPUS_ARM_PRESUME_NEON, which in a
    # fixed-point build route celt_pitch_xcorr to celt_pitch_xcorr_neon — a 32-bit ARM assembly
    # routine that is never built for aarch64 (link error). Do what the autotools build does
    # there: NEON intrinsics only (always present on arm64), no runtime detection.
    # CFLAGS land after CMake's -D flags on the compile line, so the -U wins.
    rm -rf "$SRC/build-android"
    CFLAGS="-UOPUS_ARM_PRESUME_NEON -DOPUS_ARM_MAY_HAVE_NEON_INTR" \
    cmake -S "$SRC" -B "$SRC/build-android" "${common[@]}" \
      -DOPUS_MAY_HAVE_NEON=OFF \
      -DCMAKE_TOOLCHAIN_FILE="$ANDROID_NDK_HOME/build/cmake/android.toolchain.cmake" \
      -DANDROID_ABI=arm64-v8a -DANDROID_PLATFORM="android-$API"
    cmake --build "$SRC/build-android" -j"$(nproc)"
    ;;
  *)
    echo "usage: $0 host|android" >&2
    exit 2
    ;;
esac
