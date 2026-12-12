#!/bin/bash
set -euo pipefail

cp ../ci/build-libvpx-bazel.sh third-party/libvpx/build-libvpx-bazel.sh
cp ../ci/libvpx.BUILD third-party/libvpx/BUILD
cp ../ci/flatc.BUILD third-party/flatc/BUILD
cp ../ci/yasm.BUILD third-party/yasm/BUILD
cp ../ci/package-yasm-tool.py third-party/yasm/package-tool.py

pinned="$GITHUB_WORKSPACE/control/ci/mthell.json"
asset=$(jq -er .asset "$pinned")
url=$(jq -er .url "$pinned")
digest=$(jq -er .sha256 "$pinned")
archive=third-party/mthell-engine/prebuilt/aarch64-apple-ios-sim/libmthell_engine_ffi.a
mkdir -p "$(dirname "$archive")"
curl --fail --silent --show-error --location --retry 3 "$url/$asset" --output "$archive"
printf '%s  %s\n' "$digest" "$archive" | shasum -a 256 --check
