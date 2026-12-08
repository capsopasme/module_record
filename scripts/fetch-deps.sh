#!/usr/bin/env bash
# Fetches the two native dependencies at pinned revisions and verifies them.
#   DEPS=<dir> scripts/fetch-deps.sh        (default: ./deps)
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
DEPS=${DEPS:-$ROOT/deps}

OPUS_REPO=https://github.com/xiph/opus.git
OPUS_TAG=v1.6.1
OPUS_COMMIT=22244de5a79bd1d6d623c32e72bf1954b56235be

TENVAD_REPO=https://github.com/TEN-framework/ten-vad.git
TENVAD_COMMIT=d3bf5b1719f89e81c91d42c9bdc6b23fa5cf6a76
TENVAD_ANDROID_SHA256=6bc63b352ff5d0752b7c90ca7eb0b23189d5e9cbea9979f82fac962d2ac3c5a5
TENVAD_LINUX_SHA256=5abfe6bf6e9a4fcea6b440240f0a9a0f431ab5006e48a4e16465ebe681ffd90f

mkdir -p "$DEPS"

checkout() { # dir repo commit [tag]
  local dir=$1 repo=$2 rev=$3 tag=${4:-}
  if [ ! -d "$dir/.git" ]; then
    git init -q "$dir"
    git -C "$dir" remote add origin "$repo"
  fi
  if [ "$(git -C "$dir" rev-parse -q --verify HEAD 2>/dev/null)" != "$rev" ]; then
    if [ -n "$tag" ]; then
      # fetch the tag itself: libopus derives its version string from `git describe`
      git -C "$dir" fetch -q --depth 1 origin "refs/tags/$tag:refs/tags/$tag"
      git -C "$dir" checkout -q --detach "$tag"
    else
      git -C "$dir" fetch -q --depth 1 origin "$rev"
      git -C "$dir" checkout -q --detach FETCH_HEAD
    fi
  fi
  local got
  got=$(git -C "$dir" rev-parse HEAD)
  [ "$got" = "$rev" ] || { echo "$dir: expected $rev, got $got" >&2; exit 1; }
}

verify() { # file sha256
  local got
  got=$(sha256sum "$1" | cut -d' ' -f1)
  [ "$got" = "$2" ] || { echo "sha256 mismatch: $1 ($got)" >&2; exit 1; }
}

echo "libopus $OPUS_TAG ($OPUS_COMMIT)"
checkout "$DEPS/opus" "$OPUS_REPO" "$OPUS_COMMIT" "$OPUS_TAG"

echo "TEN VAD $TENVAD_COMMIT"
checkout "$DEPS/ten-vad" "$TENVAD_REPO" "$TENVAD_COMMIT"
verify "$DEPS/ten-vad/lib/Android/arm64-v8a/libten_vad.so" "$TENVAD_ANDROID_SHA256"
verify "$DEPS/ten-vad/lib/Linux/x64/libten_vad.so" "$TENVAD_LINUX_SHA256"

echo "deps ok: $DEPS"
