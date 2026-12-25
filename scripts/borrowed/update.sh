# Sourced only from the fixed launchd wrapper, as the non-admin service user.
# The signed manifest declares its role. The launcher owns all executable paths.
event() { printf '%s update %s\n' "$(date -u +%FT%TZ)" "$*" >&2; }
record() {
    printf '%s\n' "$2" >"$store/.$1.$$" && mv -f "$store/.$1.$$" "$store/$1"
}
number() {
    local n
    n=$(cat "$store/$1" 2>/dev/null || true)
    if [[ "$n" =~ ^[1-9][0-9]{0,15}$ ]]; then echo "$n"; else echo 0; fi
}
settings() {
    local k v count=0
    while IFS='=' read -r k v; do
        [[ "$v" =~ ^[1-9][0-9]{0,2}$ ]] || return 1
        case "$k" in
            CITRUS_BATTERY_MIN_PERCENT) ((v>=50 && v<=100)) || return 1 ;;
            CITRUS_BATTERY_CORE_PERCENT) ((v==25 || v==50)) || return 1 ;;
            CITRUS_ACTIVE_JOBS) ((v>=2 && v<=9)) || return 1 ;;
            CITRUS_IDLE_JOBS) ((v>=3 && v<=13)) || return 1 ;;
            CITRUS_ACTIVE_SLOTS) ((v<=3)) || return 1 ;;
            CITRUS_IDLE_SLOTS) ((v<=4)) || return 1 ;;
            CITRUS_ACTIVE_GIB) ((v<=24)) || return 1 ;;
            CITRUS_IDLE_GIB) ((v<=36)) || return 1 ;;
            *) return 1 ;;
        esac
        export "$k=$v" || return 1
        count=$((count+1))
    done < "$1/limits"
    [ "$count" = 8 ] && [ "$(cut -d= -f1 "$1/limits" | sort -u | wc -l)" -eq 8 ]
}
verify_release() (
    local d=$1 gen=$2 tag n sha f
    cd "$d" || exit 1
    for f in manifest signature citrus probe limits native.sh; do
        [ -f "$f" ] && [ ! -L "$f" ] || exit 1
    done
    /usr/bin/openssl dgst -sha256 -verify "$r/release.pem" -signature signature manifest >/dev/null 2>&1 || exit 1
    read -r tag n sha <manifest || exit 1
    [[ "$tag" = CITRUS_MACBOOK_V1 || "$tag" = CITRUS_MACBOOK_BROKER_V2 ]] || exit 1
    [[ "$gen" = "$n" && "$sha" =~ ^[0-9a-f]{40}$ ]] || exit 1
    { printf '%s %s %s\n' "$tag" "$gen" "$sha"; shasum -a 256 citrus probe limits native.sh; } |
        cmp -s - manifest || exit 1
    settings "$d" || exit 1
    codesign --verify citrus && codesign --verify probe
)
# Bound both readiness checks together, including any children they start.
health() (
    local d=$1 work=$2
    settings "$d" || exit 1
    cd "$work" || exit 1
    /usr/bin/perl -MPOSIX -e '
        my $pid=fork(); die unless defined $pid;
        if (!$pid) { POSIX::setsid(); exec @ARGV; exit 1 }
        $SIG{ALRM}=sub { kill 9,-$pid; kill 9,$pid; exit 124 };
        alarm 60; waitpid($pid,0); my $ok=$?==0; alarm 0; kill 9,-$pid; exit !$ok
    ' /bin/bash -eu -c '
        root=$1 data=$2 dir=$3 work=$4
        /usr/bin/sandbox-exec -D ROOT="$root" -D DATA="$data" -D WORKER="$dir" \
            -f "$root/condition.sb" "$dir/probe" self-test >condition.ready
        grep -qx CITRUS_CONDITION_READY condition.ready
        /usr/bin/env -i PATH=/usr/bin:/bin HOME="$work" CITRUS_NO_PIN=1 \
            /usr/bin/sandbox-exec -D ROOT="$root" -D DATA="$data" -D WORKER="$dir" \
            -D TOOLS="$root/native" -D WORK="$work" -D INPUT="$work" \
            -f "$root/native.sb" "$dir/citrus" pool borrowed-task >worker.ready
        grep -qx CITRUS_WORKER_READY worker.ready
    ' ready "$r" "$HOME" "$d" "$work" 2>/dev/null
)
activate() {
    local d=$1 gen=$2 work old tag head sha result=0
    if ! verify_release "$d" "$gen"; then
        event "rejected generation=$gen signature, digest or settings invalid"
        return 1
    fi
    old=$(number current)
    read -r tag head sha <"$d/manifest"
    if [ "$tag" = CITRUS_MACBOOK_V1 ] && [ "$old" != 0 ] &&
        grep -q '^CITRUS_MACBOOK_BROKER_V2 ' "$store/$old/manifest"; then
        event "rejected generation=$gen worker-only release after broker activation"
        return 1
    fi
    chmod 500 "$d/citrus" "$d/probe" || return 1
    work=$(mktemp -d "$HOME/cache/.tmp.ready.XXXXXXXX") || return 1
    event "verified generation=$gen starting readiness check (60s)"
    health "$d" "$work" || result=$?
    rm -rf "$work"
    if [ "$result" != 0 ]; then
        event "rollback generation=$gen readiness failed status=$result keeping $(number current)"
        return 1
    fi
    [ "$gen" -gt "$old" ] || return 1
    [ ! -e "$store/$gen" ] || rm -rf "$store/$gen"
    mv "$d" "$store/$gen" || return 1
    record previous "$old" && record current "$gen" || return 1
    event "activated generation=$gen previous=$old"
}
select_worker() {
    local gen prev next tmp fetched sha seed f candidate failed
    store=$HOME/releases
    mkdir -p "$store"
    gen=$(number current)
    failed=
    if [ "$gen" != 0 ]; then
        if ! verify_release "$store/$gen" "$gen"; then
            failed='local integrity failure'
        elif [ "$(number broker-pending)" = "$gen" ] && [ "$(number broker-ready)" != "$gen" ]; then
            failed='broker stopped before readiness'
        fi
    fi
    if [ -n "$failed" ]; then
        prev=$(number previous)
        event "rollback generation=$gen $failed"
        record rejected "$gen"
        if [ "$prev" != 0 ] && verify_release "$store/$prev" "$prev"; then
            record current "$prev"
        else
            record current 0
        fi
        gen=$(number current)
    fi
    if [ "$gen" = 0 ]; then
        seed=$(awk 'NR==1 {print $2}' "$r/manifest")
        [[ "$seed" =~ ^[1-9][0-9]{0,15}$ ]] || return 1
        tmp=$(mktemp -d "$store/.seed.XXXXXXXX")
        for f in manifest signature citrus probe limits native.sh; do cp "$r/$f" "$tmp/$f"; done
        activate "$tmp" "$seed" || { rm -rf "$tmp"; return 1; }
        gen=$seed
    fi
    next=$(number rejected)
    if [ "$gen" -gt "$next" ]; then next=$gen; fi
    if "$r/probe" registered 2>/dev/null; then
        tmp=$(mktemp -d "$store/.fetch.XXXXXXXX")
        if fetched=$(CITRUS_CHANNEL_GENERATION=$next /usr/bin/perl -e 'alarm 120; exec @ARGV or exit 1' "$r/citrus" pool fetch latest "$tmp" --borrowed 2>/dev/null); then
            read -r candidate sha <<<"$fetched" || true
            if [[ "$candidate" =~ ^[1-9][0-9]{0,15}$ ]] && [ "$candidate" -gt "$next" ]; then
                event "downloaded generation=$candidate"
                if activate "$tmp" "$candidate"; then
                    gen=$candidate
                else
                    record rejected "$candidate"
                fi
                next=$candidate
            fi
        else
            event "fetch failed, retaining generation=$gen"
        fi
        rm -rf "$tmp"
    fi
    prev=$(number previous)
    for f in "$store"/*; do
        [[ "${f##*/}" =~ ^[1-9][0-9]{0,15}$ ]] || continue
        [ "$f" = "$store/$gen" ] || [ "$f" = "$store/$prev" ] || rm -rf "$f"
    done
    export CITRUS_BORROWED_RELEASE="$store/$gen" CITRUS_CHANNEL_GENERATION="$next"
    settings "$CITRUS_BORROWED_RELEASE"
    CITRUS_WORKER_VERSION=$(awk 'NR==1 {print $3}' "$CITRUS_BORROWED_RELEASE/manifest")
    export CITRUS_WORKER_VERSION
    event "running generation=$gen"
}

launch_broker() {
    select_worker
    local tag gen sha
    read -r tag gen sha <"$CITRUS_BORROWED_RELEASE/manifest"
    if [ "$tag" = CITRUS_MACBOOK_BROKER_V2 ]; then
        verify_release "$CITRUS_BORROWED_RELEASE" "$gen" || return 1
        record broker-pending "$gen"
        export CITRUS_BORROWED_ROOT="$r"
        exec "$CITRUS_BORROWED_RELEASE/citrus" pool borrowed --share 13 --slots 3
    fi
    exec "$r/citrus" pool borrowed --share 13 --slots 3
}
