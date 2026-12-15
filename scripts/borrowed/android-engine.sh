#!/bin/bash
# The signed broker supplies the arguments and pre-opens the sole output.
set -euo pipefail
umask 077
tools=$1 input=$2 work=$3 head=$4
export HOME="$work" CARGO_HOME="$work/cargo" TMPDIR="$work/tmp"
export PATH="$tools/rust/bin:/usr/bin:/bin:/usr/sbin:/sbin"
export CARGO_NET_OFFLINE=true GIT_CONFIG_NOSYSTEM=1 GIT_TERMINAL_PROMPT=0 XCRUN_NOCACHE=1
export ANDROID_HOME="$tools/android/sdk"
# Keep the release cache independent of Gradle and the APK build tree.
export TELENOK_ANDROID_CACHE="$CITRUS_ANDROID_CACHE"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$ANDROID_HOME/ndk/27.2.12479018/toolchains/llvm/prebuilt/darwin-x86_64/bin/aarch64-linux-android23-clang"
mkdir -p "$TELENOK_ANDROID_CACHE" "$CARGO_HOME" "$TMPDIR" "$work/bin" "$work/tree" "$work/sysroot/lib/rustlib"
# Avoid the /usr/bin/git xcrun shim, which tries to write a cache outside the slot.
if [ -x /Library/Developer/CommandLineTools/usr/bin/git ]; then
    ln -s /Library/Developer/CommandLineTools/usr/bin/git "$work/bin/git"
elif [ -x /Applications/Xcode.app/Contents/Developer/usr/bin/git ]; then
    ln -s /Applications/Xcode.app/Contents/Developer/usr/bin/git "$work/bin/git"
fi
export PATH="$work/bin:$PATH"
cd "$work/tree"
echo "stage Garvis $head for Android arm64-v8a" >&2
git init -q
git index-pack --stdin < "$input/tree.pack" >/dev/null
printf '%s\n' "$head" >.git/shallow
git update-ref --no-deref HEAD "$head"
git read-tree -mu HEAD
# The tag tree holds only the explicit offline build inputs, not Git history.
extras=$(git cat-file --batch-all-objects --batch-check='%(objecttype) %(objectname)' | awk '$1=="tag" {print $2}')
test "$(git cat-file tag "$extras" | tail -1)" = "android-engine $head"
echo "stage offline Rust dependencies" >&2
git cat-file blob "$extras:vendor.tar.gz" | tar -xz -C "$PWD"
git cat-file blob "$extras:rustc-version" > "$work/rustc-version"
rustc -vV > "$work/installed-rustc-version"
cmp "$work/rustc-version" "$work/installed-rustc-version"
git cat-file blob "$extras:rust-std.tar.gz" | tar -xz -C "$work/sysroot/lib/rustlib"
ln -s "$tools/rust/lib/rustlib/aarch64-apple-darwin" "$work/sysroot/lib/rustlib/aarch64-apple-darwin"
# The standard wrapper supplies the Android NDK flags and exported symbol set.
export CITRUS_REAL_RUSTC="$tools/rust/bin/rustc" CITRUS_RUST_SYSROOT="$work/sysroot"
export RUSTC="$work/bin/rustc-sysroot"
printf '%s\n' '#!/bin/sh' 'exec "$CITRUS_REAL_RUSTC" --sysroot "$CITRUS_RUST_SYSROOT" "$@"' > "$RUSTC"
chmod 500 "$RUSTC"
git cat-file blob "$extras:build-mthell-mac.sh" > "$work/build-mthell-mac.sh"
# Force a rebuild of the output even if a previous request for the commit passed.
export TELENOK_MTHELL_REBUILD=1
bundle=$(/bin/bash "$work/build-mthell-mac.sh" "$PWD" arm64-v8a) || exit 78
# Write to the inode the broker opened before the sandbox started.
cat "$bundle/arm64-v8a/libmthell_engine.so" > "$work/android-engine.so"
