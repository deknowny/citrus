#!/bin/bash
set -euo pipefail

if [[ ${RUNNER_ENVIRONMENT:-} != github-hosted ]]; then
    echo "The simulator smoke test requires a GitHub-hosted runner" >&2
    exit 1
fi

output=$1
ipa=$(find "$output/stage/bazel-out" -name Telegram.ipa -type f)
mkdir "$output/unpacked"
ditto -x -k "$ipa" "$output/unpacked"
apps=("$output/unpacked/Payload/"*.app)
[[ ${#apps[@]} -eq 1 && -d ${apps[0]} ]]
app=${apps[0]}
bundle=$(/usr/libexec/PlistBuddy -c 'Print CFBundleIdentifier' "$app/Info.plist")
[[ $bundle == org.example.TelenokCI ]]
codesign --verify --deep --strict "$app"

selection=$(xcrun simctl list runtimes --json | jq -er '
    [.runtimes[] | select(.isAvailable and (.identifier | startswith("com.apple.CoreSimulator.SimRuntime.iOS-")))
     | {identifier, version, phone: ([.supportedDeviceTypes[]? | select(.productFamily == "iPhone")] | first.identifier)}
     | select(.phone)]
    | sort_by(.version | split(".") | map(tonumber)) | last
    | select(. != null) | [.identifier, .phone] | @tsv
')
IFS=$'\t' read -r runtime device_type <<< "$selection"
device=$(xcrun simctl create "Telenok Citrus CI" "$device_type" "$runtime")
cleanup() {
    xcrun simctl shutdown "$device" >/dev/null 2>&1 || true
    xcrun simctl delete "$device" >/dev/null 2>&1 || true
}
trap cleanup EXIT

xcrun simctl bootstatus "$device" -b
xcrun simctl install "$device" "$app"
launch=$(xcrun simctl launch "$device" "$bundle")
pid=${launch##*: }
[[ $pid =~ ^[0-9]+$ ]]
sleep 10
if ! kill -0 "$pid"; then
    executable=$(/usr/libexec/PlistBuddy -c 'Print CFBundleExecutable' "$app/Info.plist")
    xcrun simctl spawn "$device" log show --last 1m --predicate "process == '$executable'" >&2 || true
    exit 1
fi
printf '%s launched on %s and remained running for ten seconds\n' "$bundle" "$runtime"
