#!/bin/sh
# Installed under each intercepted tool's name.
set -eu
tool=${0##*/}
shim_dir=${0%/*}
agent=${CODEX_THREAD_ID:-}${CLAUDECODE:-}${CLAUDE_CODE_ENTRYPOINT:-}
# Host lanes must use the installed version even in scratch directories or
# projects pinned before this lane existed. Other Citrus commands keep the pin.
if [ "$tool" = citrus ] && [ -n "$agent${CITRUS_POOL_RUN:-}" ]; then
    for arg do
        case "$arg" in
            --json|--text) continue ;;
            lane)
                # ~/.config/citrus/lane-offload may run the lane's command on a
                # pool machine (75: run it here). It sees the whole command line.
                if [ -z "${CITRUS_OFFLOADING:-}" ] && [ -x "${HOME:-}/.config/citrus/lane-offload" ]; then
                    status=0
                    CITRUS_OFFLOADING=1 "${HOME:-}/.config/citrus/lane-offload" "$PWD" citrus "$@" || status=$?
                    [ "$status" = 75 ] || exit "$status"
                fi
                CITRUS_NO_PIN=1 exec "$shim_dir/../citrus" "$@" ;;
            *) break ;;
        esac
    done
fi
# Resolve against the caller's PATH, skipping this directory even if repeated.
search_path=
separator=
rest=$PATH:
while [ -n "$rest" ]; do
    dir=${rest%%:*}
    rest=${rest#*:}
    if [ "$dir" != "$shim_dir" ]; then
        search_path=$search_path$separator$dir
        separator=:
    fi
done
real=$(PATH=$search_path command -v "$tool") || {
    printf 'citrus: %s is missing from PATH\n' "$tool" >&2
    exit 127
}

if [ -z "$agent" ]; then
    exec "$real" "$@"
fi
# Agent builds keep no incremental state: it was 8.7 of a 16 GiB worktree target
# (17.12) and sccache cannot cache incremental crates anyway.
if [ "$tool" = cargo ] && [ -z "${CARGO_INCREMENTAL:-}" ]; then
    export CARGO_INCREMENTAL=0
fi
# With ~/.config/citrus/browser-only an agent's script opens Safari windows only
# through `citrus browser hold`, which closes them. The owner's own terminal has
# no agent marks and never gets here.
if [ "$tool" = osascript ] && [ -e "${HOME:-}/.config/citrus/browser-only" ]; then
    case "$*" in
        *Safari*'make new document'*|*Safari*'make new tab'*)
            printf 'citrus: a Safari window opens only through a lease: citrus browser hold --url <page> --minutes 30 --label "<task>" (in the background), then citrus browser release\n' >&2
            exit 64 ;;
    esac
fi
# This Mac already has an owner-facing Citrus Xcode shim. Avoid a second
# lease when the agent shim is responsible for admitting the invocation.
case "$tool" in
    xcodebuild|xcrun)
        if [ "$real" = "$HOME/.local/bin/$tool" ] && [ -x "/usr/bin/$tool" ]; then
            real=/usr/bin/$tool
        fi ;;
esac
if [ -n "${CITRUS_LANE:-}" ]; then
    exec "$real" "$@"
fi

# Does the command name a simulator that is leased now? Its lease holds the lane,
# so waiting for the lane would be waiting for the caller's own `citrus device hold`.
held_device() {
    for arg do
        case "$arg" in
            booted|????????-????-????-????-????????????)
                CITRUS_NO_PIN=1 "$shim_dir/../citrus" device leased "$arg" >/dev/null 2>&1
                return ;;
        esac
    done
    return 1
}

needs_lane() (
    case "${1:-}" in
        -V|--version|--help|-h) return 1 ;;
        version|help)
            case "$tool" in bazel|bazelisk) return 0 ;; *) return 1 ;; esac ;;
        '')
            [ "$tool" = xcodebuild ] || return 1
            printf 'mac-xcode\n'
            return ;;
    esac
    case "$tool" in
        cargo)
            case "$1" in +*) shift ;; esac
            case "${1:-}" in
                fmt|metadata|locate-project|pkgid|tree|version|help|-V|--version|--list|'') return 1 ;;
                *) return 0 ;;
            esac ;;
        rustc)
            case "$1" in --print|--print=*|--explain|--explain=*|-vV) return 1 ;; esac
            return 0 ;;
        pnpm|npm|npx)
            case "$1" in -v) return 1 ;; esac
            # Cached installs may still contain lifecycle scripts, which keep
            # this PATH and are intercepted if they invoke a heavy tool.
            for arg do
                case "$arg" in
                    install|i|ci|add|fetch|list|ls|why|config|view|ping|root|prefix) return 1 ;;
                    run|run-script|exec|dlx|build|test|t|tst|e2e|build:*|test:*|e2e:*) return 0 ;;
                esac
            done
            [ "$tool" != npm ] ;;
        node)
            case "$1" in
                -v) return 1 ;;
                --run) case "${2:-}" in build|test|e2e|build:*|test:*|e2e:*) return 0 ;; esac ;;
                --run=build|--run=test|--run=e2e|--run=build:*|--run=test:*|--run=e2e:*) return 0 ;;
            esac
            # Also catches shebangs such as node_modules/.bin/next.
            for arg do
                case "${arg##*/}" in
                    next|next.js|next-cli.js|playwright|playwright.js)
                        case "$*" in *' --version'|*' --help') return 1 ;; esac
                        return 0 ;;
                esac
            done
            return 1 ;;
        xcodebuild)
            case "$1" in
                -version|-list|-showsdks|-showBuildSettings|-showdestinations|-help|-usage|-find|-checkFirstLaunchStatus) return 1 ;;
            esac
            printf 'mac-xcode\n'
            return ;;
        bazel|bazelisk)
            # Even info and query can start a persistent Bazel server.
            for arg do
                case "$arg" in
                    --version|--help|-h|shutdown) return 1 ;;
                    -*) continue ;;
                    *) return 0 ;;
                esac
            done
            return 1 ;;
        swift|swiftc|swift-*)
            case "$tool" in
                swift-demangle) return 1 ;;
                swift-build|swift-test|swift-run|swift-package)
                    set -- "${tool#swift-}" "$@" ;;
            esac
            case "$1" in
                -version|--print-target-info|-print-target-info|-help|-help-hidden) return 1 ;;
                build|test|run)
                    shift
                    for arg do
                        case "$arg" in --show-bin-path|--help|-h) return 1 ;; --) break ;; esac
                    done ;;
                package)
                    case "${2:-}" in
                        describe|dump-package|show-dependencies|--help|-h|'') return 1 ;;
                    esac ;;
            esac
            return 0 ;;
        xcrun)
            while [ "$#" -gt 0 ]; do
                case "$1" in
                    -f|--find|--show-*) return 1 ;;
                    -sdk|--sdk|-toolchain|--toolchain)
                        [ "$#" -ge 2 ] || return 1
                        shift 2 ;;
                    -r|--run|-v|--verbose|-l|--log|-n|--no-cache|-k|--kill-cache|--sdk=*|--toolchain=*) shift ;;
                    --) shift; break ;;
                    *) break ;;
                esac
            done
            tool=${1:-}
            tool=${tool##*/}
            [ "$#" -gt 0 ] || return 1
            shift
            case "$tool" in
                swift|swiftc|swift-*|xcodebuild) needs_lane "$@" ;;
                simctl)
                    case "${1:-}" in
                        boot) printf 'mac-sim\n' ;;
                        install|launch|io|spawn)
                            ! held_device "$@" || return 1
                            printf 'mac-sim\n' ;;
                        *) return 1 ;;
                    esac ;;
                *) return 1 ;;
            esac
            return ;;
        rustup)
            [ "$1" = run ] || return 1
            shift
            [ "${1:-}" != --install ] || shift
            [ "$#" -ge 2 ] || return 1
            shift
            tool=${1:-}
            tool=${tool##*/}
            shift
            case "$tool" in cargo|rustc) needs_lane "$@" ;; *) return 1 ;; esac
            return ;;
        docker)
            for arg do
                case "$arg" in
                    build|bake) return 0 ;;
                    buildx|compose) continue ;;
                    inspect|ps|images|logs|version|info|pull|push|run|exec|ls|create) return 1 ;;
                esac
            done
            return 1 ;;
        playwright|next) case "$1" in -v) return 1 ;; esac; return 0 ;;
    esac
    return 1
)
if lane=$(needs_lane "$@"); then
    lane=${lane:-heavy}
    # A host may hand heavy work to an idle pool machine (18.12): the executable
    # ~/.config/citrus/lane-offload gets the directory and the command, runs it
    # elsewhere and returns its verdict, or exits 75 to leave it to the lane.
    if [ "$lane" = heavy ] && [ -x "${HOME:-}/.config/citrus/lane-offload" ]; then
        status=0
        "${HOME:-}/.config/citrus/lane-offload" "$PWD" "$tool" "$@" || status=$?
        [ "$status" = 75 ] || exit "$status"
    fi
    if [ -z "${CITRUS_NO_PIN:-}" ]; then
        CITRUS_NO_PIN=1 exec "$shim_dir/../citrus" lane run "$lane" --label "$tool ${1:-}" -- /usr/bin/env -u CITRUS_NO_PIN "$real" "$@"
    fi
    exec "$shim_dir/../citrus" lane run "$lane" -- "$real" "$@"
fi
exec "$real" "$@"
