# Runs inside the batch image with the target volume as the working directory.
set -eu
limit=$1

usage_kib() {
    usage=$(du -sk .) || return
    printf '%s\n' "${usage%%[!0-9]*}"
}

# Cargo uses target/<profile> and target/<triple>/<profile>. Avoid traversing
# symlinked directories and leave unrelated files in the volume alone.
is_profile() {
    [ -d "$1" ] && [ ! -L "$1" ] &&
        { [ -d "$1/deps" ] || [ -d "$1/.fingerprint" ] || [ -d "$1/incremental" ]; }
}

last_use() {
    # Query files only: walking directories can update their access times.
    times=$(find "$1" -type f -exec stat -c '%X %Y' {} +) || return
    printf '%s\n' "$times" |
        awk 'BEGIN { latest = 0 } { if ($1 > latest) latest = $1; if ($2 > latest) latest = $2 } END { print latest }'
}

trim_oldest() {
    kind=$1
    while [ "$used" -gt "$limit" ]; do
        oldest=
        for profile in ./* ./[^.]*/[^.]*; do
            parent=${profile%/*}
            [ ! -L "$parent" ] && ! is_profile "$parent" && is_profile "$profile" || continue
            candidate=$profile
            if [ "$kind" = incremental ]; then
                candidate=$profile/incremental
                [ -d "$candidate" ] && [ ! -L "$candidate" ] || continue
            fi
            age=$(last_use "$candidate")
            if [ -z "$oldest" ] || [ "$age" -lt "$oldest_use" ]; then
                oldest=$candidate
                oldest_use=$age
            fi
        done
        [ -n "$oldest" ] || break
        rm -rf "$oldest"
        used=$(usage_kib)
    done
}

used=$(usage_kib)
before=$used
trim_oldest incremental
trim_oldest profile
if [ "$used" -lt "$before" ]; then
    printf 'trimmed from %s to %s KiB\n' "$before" "$used"
fi
if [ "$used" -gt "$limit" ]; then
    printf 'still above %s KiB (%s KiB remain outside Cargo profiles)\n' "$limit" "$used"
fi
