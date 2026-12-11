#!/bin/bash
set -euo pipefail

source_xib=$1
report=$2
scratch=$(mktemp -d "${RUNNER_TEMP}/nib-inputs.XXXXXXXX")
mkdir -p "$scratch/linked" "$scratch/copied" "$report"
ln -s "$source_xib" "$scratch/linked/StartBoard.xib"
cp -p "$source_xib" "$scratch/copied/StartBoard.xib"

compile() {
    local name=$1
    local input=$2
    mkdir "$report/$name"
    xcrun --sdk iphonesimulator ibtool --compile "$report/$name/StartBoard.nib" \
        --minimum-deployment-target 15.0 --target-device iphone --target-device ipad \
        --module Telegram "$input" > "$report/$name.log" 2>&1
    find "$report/$name" -type f -exec shasum -a 256 {} + >> "$report/$name.log"
}

compile original "$source_xib"
compile linked "$scratch/linked/StartBoard.xib"
compile copied "$scratch/copied/StartBoard.xib"
compile original-repeat "$source_xib"
