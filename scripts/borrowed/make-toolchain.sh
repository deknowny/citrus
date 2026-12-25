#!/bin/bash
# Pack a Rust toolchain of this Mac for the MacBook: make-toolchain.sh VERSION OUT.tar.xz
# Prints the line for native.sh. The components are those of the bundled toolchain.
set -euo pipefail
version=${1:?version} out=${2:?output file}
from="$(rustup run "$version" rustc --print sysroot)"
[ "$("$from/bin/rustc" --version | cut -d' ' -f2)" = "$version" ]
for part in bin/cargo bin/cargo-clippy bin/clippy-driver bin/rustfmt \
    lib/rustlib/{aarch64-apple-darwin,aarch64-apple-ios,aarch64-apple-ios-sim,wasm32-unknown-unknown,x86_64-unknown-linux-musl}/lib; do
    [ -e "$from/$part" ] || { echo "missing $part in $version" >&2; exit 1; }
done
tar -cf - -C "$from" --exclude share bin lib | xz -T2 -6 >"$out"
echo "# citrus-toolchain $version $(shasum -a 256 "$out" | cut -d' ' -f1)"
