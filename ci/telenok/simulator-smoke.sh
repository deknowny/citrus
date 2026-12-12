#!/bin/bash
set -euo pipefail

if [[ ${RUNNER_ENVIRONMENT:-} != github-hosted ]]; then
    echo "The simulator smoke test requires a GitHub-hosted runner" >&2
    exit 1
fi

output=$1
booted_device=${2:-}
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
existing=$(xcrun simctl list devices --json | jq -r --arg runtime "$runtime" '
    [.devices[$runtime][]? | select(.isAvailable and ((.deviceTypeIdentifier // "") | contains("iPhone")))]
    | sort_by(if .state == "Booted" then 0 else 1 end) | first.uuid // empty
')
for attempt in 1 2; do
    if [[ -n "$booted_device" ]]; then
        device=$booted_device
        printf 'Reusing the simulator booted for the preceding IPA %s\n' "$device"
        break
    elif [[ $attempt == 1 && -n $existing ]]; then
        device=$existing
        printf 'Using the runner image simulator %s for %s\n' "$device" "$runtime"
    else
        device=$(xcrun simctl create "Telenok Citrus CI $attempt" "$device_type" "$runtime")
    fi
    boot_log="$output/simulator-boot-$attempt.log"
    boot_status=0
    python3 - "$device" "$boot_log" <<'PY' || boot_status=$?
import subprocess
import sys

device, log = sys.argv[1:]
with open(log, 'w') as stream:
    try:
        result = subprocess.run(['xcrun', 'simctl', 'bootstatus', device, '-b'],
                                stdout=stream, stderr=subprocess.STDOUT, timeout=360)
    except subprocess.TimeoutExpired:
        stream.write('Simulator boot did not complete in 360 seconds\n')
        sys.exit(124)
sys.exit(result.returncode)
PY
    cat "$boot_log"
    if grep -Fq 'Data Migration Failed' "$boot_log"; then
        if [[ $attempt == 1 ]]; then
            echo 'CoreSimulator data migration failed. Booting a fresh simulator.' >&2
            continue
        fi
        echo 'CoreSimulator data migration failed on both simulators.' >&2
        exit 1
    fi
    if [[ $boot_status != 0 ]]; then
        exit "$boot_status"
    fi
    break
done
printf '%s\n' "$device" > "$output/booted-device.txt"
if xcrun simctl get_app_container "$device" "$bundle" app >/dev/null 2>&1; then
    echo "The runner simulator already contains $bundle" >&2
    exit 1
fi
xcrun simctl install "$device" "$app"
executable=$(/usr/libexec/PlistBuddy -c 'Print CFBundleExecutable' "$app/Info.plist")
touch "$output/launched-at"
launch=$(xcrun simctl launch --stdout="$output/app-stdout.log" --stderr="$output/app-stderr.log" "$device" "$bundle")
pid=${launch##*: }
[[ $pid =~ ^[0-9]+$ ]]
printf 'Installed and launched %s on %s with PID %s\n' "$bundle" "$runtime" "$pid"
sleep 10
if ! kill -0 "$pid"; then
    mkdir "$output/crashes"
    for location in "$HOME/Library/Logs/DiagnosticReports" "$HOME/Library/Developer/CoreSimulator/Devices/$device/data/Library/Logs/DiagnosticReports"; do
        if [[ -d $location ]]; then
            find "$location" -maxdepth 2 -name "$executable*.ips" -newer "$output/launched-at" -exec cp {} "$output/crashes/" \;
        fi
    done
    xcrun simctl spawn "$device" log show --last 1m --style compact \
        --predicate "eventMessage CONTAINS[c] '$bundle' OR process == 'ReportCrash'" > "$output/launch-services.log" 2>&1 || true
    app_data=$(xcrun simctl get_app_container "$device" "$bundle" data || true)
    codesign -d --entitlements "$output/effective.plist" --xml "$app" 2>/dev/null || true
    python3 ci/telenok/simulator-database-diagnostics.py "$device" "$bundle" "$app_data" "$output/effective.plist" \
        > "$output/database-diagnostics.log" 2>&1 || true
    echo "The application exited during the launch check" >&2
    exit 1
fi
printf '%s launched on %s and remained running for ten seconds\n' "$bundle" "$runtime"
