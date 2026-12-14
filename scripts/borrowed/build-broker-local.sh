#!/bin/bash
# Invoke on Home through Citrus lane heavy from the clean broker worktree.
set -euo pipefail
umask 077
output=${1:?new absolute directory for the candidate}
cache=${2:?absolute Cargo target directory}
[[ "$output" = /* && "$cache" = /* ]]
test "$(uname -sm)" = 'Darwin arm64'
head=$(git rev-parse HEAD)
test -z "$(git status --porcelain --untracked-files=no)"
mkdir "$output"
started=$(date +%s)
CARGO_TARGET_DIR="$cache" cargo build --locked --bin citrus
cp "$cache/debug/citrus" "$output/citrus"
"$output/citrus" --version | grep -F "($head)"
/usr/bin/clang -Wall -Werror -fobjc-arc -framework Foundation -framework IOKit \
    scripts/borrowed/probe.m -o "$output/probe"
"$output/probe" self-test
test "$head" = "$(git rev-parse HEAD)"
test -z "$(git status --porcelain --untracked-files=no)"
printf '%s\n' "$head" >"$output/commit"
printf 'Broker and probe built in %s seconds\n' "$(($(date +%s)-started))"
