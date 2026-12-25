#!/bin/bash
# Called with an empty environment under native.sb. No pool URL, overlays or SSH.
set -euo pipefail
umask 077
tools=$1 input=$2 work=$3 head=$4 pin=$5 target=$6 profile=$7
export PATH="$input:$tools/bin:$tools/pnpm:$tools/rust/bin:$tools/pg/bin:$work/xc:/usr/bin:/bin:/usr/sbin:/sbin"
export HOME="$work" TMPDIR="$work/tmp" CARGO_HOME="$work/cargo" CARGO_TARGET_DIR="$work/target"
export GIT_CONFIG_NOSYSTEM=1 GIT_TERMINAL_PROMPT=0 CARGO_NET_OFFLINE=true CI=true
export XCRUN_NOCACHE=1
export CITRUS_BIN="$input/citrus" CITRUS_NO_PIN=1 CITRUS_AGENT=pool:macbook CITRUS_PROTOCOL=1 CITRUS_POOL=
export CITRUS_POOL_CACHE="$work/shared" CITRUS_POOL_RUN="borrow-$$" RAYON_NUM_THREADS="$CARGO_BUILD_JOBS"
export CITRUS_POOL_SHARE="$CARGO_BUILD_JOBS" RUST_TEST_THREADS="$CARGO_BUILD_JOBS"
export GOMAXPROCS="$CARGO_BUILD_JOBS" UV_THREADPOOL_SIZE="$CARGO_BUILD_JOBS"
echo "stage workspace for $target" >&2
mkdir -p "$TMPDIR" "$CITRUS_POOL_CACHE" "$work/tree"
# git, cc, python3 and the rest of /usr/bin are xcrun shims. This sandbox denies their cache file, so each call
# searched Xcode again: 4 s instead of 20 ms (measured 23.12). The same tools of the selected Xcode are called directly.
mkdir -p "$work/xc"
if xcode=$(/usr/bin/xcode-select -p 2>/dev/null) && [ -d "$xcode" ]; then
    chain="$xcode/Toolchains/XcodeDefault.xctoolchain/usr/bin"
    [ -d "$chain" ] || chain="$xcode/usr/bin"
    for tool in git python3 make cc c++ clang clang++ ld ar as ranlib strip nm otool libtool lipo size \
        install_name_tool dsymutil codesign_allocate m4 bison flex; do
        for real in "$chain/$tool" "$xcode/usr/bin/$tool"; do
            if [ -x "$real" ]; then ln -sf "$real" "$work/xc/$tool"; break; fi
        done
    done
    # A shim also names the SDK; rustc asks xcrun for it unless it is set.
    for sdk in "$xcode/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk" "$xcode/SDKs/MacOSX.sdk"; do
        if [ -d "$sdk" ]; then export SDKROOT="$sdk"; break; fi
    done
fi
# `mktemp -t` ignores TMPDIR on macOS and asks for the account's own temporary folder, which this sandbox denies.
cat >"$work/xc/mktemp" <<'MKTEMP'
#!/bin/bash
args=()
while (($#)); do
    case "$1" in
        -t) name=${2:?}; shift 2; [[ $name == *XXX ]] || name=$name.XXXXXXXX; args+=("${TMPDIR:?}/$name") ;;
        *) args+=("$1"); shift ;;
    esac
done
((${#args[@]})) && [[ ${args[*]} != -d ]] || args+=("${TMPDIR:?}/tmp.XXXXXXXXXX")
exec /usr/bin/mktemp "${args[@]}"
MKTEMP
chmod 700 "$work/xc/mktemp"
case "$target" in
    docs.*|ci.*|citrus.plan-tests|game.godot-headless|build-android|android-apk) ;;
    *) echo "stage offline Rust dependencies" >&2; tar -xf "$tools/cargo.tar" -C "$work" ;;
esac
mkdir -p "$HOME/.cache/garvis"
cp -R "$tools/hrust" "$HOME/.cache/garvis/"
cd "$work/tree"
echo "stage source checkout" >&2
git init -q
git index-pack --stdin < "$input/tree.pack" >/dev/null
echo "$head" >.git/shallow
git update-ref --no-deref HEAD "$head"
git read-tree -mu HEAD
test "$(git rev-parse HEAD)" = "$head"
# Offline Cargo inputs Home stages beside a Garvis snapshot (stage-native.py, 16.12):
# the hRust Git dependency of Cargo.lock and two registry crates newer than the
# toolchain's cargo.tar. Each blob is bound to its checksum here; without them every
# Garvis Rust check failed with "can't checkout hrust.git: offline mode".
if [ -d "$CARGO_HOME" ] && [ -f Cargo.lock ]; then
    hrust=$(sed -n 's|^source = "git+https://github.com/deknowny/hrust.git?rev=\([0-9a-f]\{40\}\)#\1"$|\1|p' Cargo.lock | head -1)
    case "$hrust" in
        1b2d0fed8f29961e336babfa302d887c35560f77)
            seed=355ab56434319b033a29509f833a5f7279c04cff
            sum=4baac7c952933c7d450dc575ae485616b2c11ef0a610c770091890da68c03045 ;;
        8392dc311776ea435f080b1a0e1cc0aa48d99952)
            seed=055f60c6d0b926953f0fbb9167f8d0d73b77e55d
            sum=419e7c6b72da7b913102542a3d0cd7b45872304dfaeb24317025f430d230d48d ;;
        *) seed= ;;
    esac
    if [ -n "$seed" ] && git cat-file -e "$seed" 2>/dev/null; then
        echo "stage offline hRust $hrust" >&2
        db="$CARGO_HOME/git/db/hrust-99ec3f89f559a0b5"
        [ -d "$db" ] || git init -q --bare "$db"
        if ! git -C "$db" cat-file -e "$hrust^{commit}" 2>/dev/null; then
            git cat-file blob "$seed" >"$work/hrust.pack"
            (cd "$work"; echo "$sum  hrust.pack" | shasum -a 256 -c - >/dev/null)
            git -C "$db" index-pack --stdin <"$work/hrust.pack" >/dev/null
            echo "$hrust" >>"$db/shallow"
            git -C "$db" update-ref refs/heads/citrus-offline "$hrust"
        fi
    fi
    overlay=60bce7c152bad911fa399a36556a86cef975374a
    if git cat-file -e "$overlay" 2>/dev/null; then
        echo "stage offline registry overlay" >&2
        git cat-file blob "$overlay" >"$work/overlay.tgz"
        (cd "$work"; echo 'ba183455cdee8b9422d8663a5e3646ea420a7f3998f415cedd4ac38fbb828bf2  overlay.tgz' | shasum -a 256 -c - >/dev/null)
        mkdir -p "$CARGO_HOME/registry"
        tar -xzf "$work/overlay.tgz" -C "$CARGO_HOME/registry"
    fi
    # The registry crates of this Cargo.lock that cargo.tar lacks (stage-native.py,
    # 16.12 day): an annotated tag citrus-cargo-overlay names the .tar.gz blob. Each
    # crate's sha256 equals its Cargo.lock checksum on Home; only crates.io cache and
    # index-cache paths are accepted.
    git cat-file --batch-all-objects --batch-check='%(objecttype) %(objectname)' >"$work/objects.txt"
    for tag in $(sed -n 's/^tag //p' "$work/objects.txt"); do
        git cat-file tag "$tag" >"$work/tag.txt"
        grep -qx 'type blob' "$work/tag.txt" || continue
        blob=$(sed -n 's/^object \([0-9a-f]\{40\}\)$/\1/p' "$work/tag.txt" | head -1)
        [ -n "$blob" ] || continue
        # Git sources of Cargo.lock beyond hRust (16.12 evening: zray/rock branches):
        # tag citrus-git-overlay carries "db <name>-<16 hex> <rev>" and a Git pack of
        # the rev's history from Home's own Cargo git database. Accepted only when the
        # pack really holds that commit and Cargo.lock pins it.
        if grep -qx 'tag citrus-git-overlay' "$work/tag.txt"; then
            line=$(grep -E '^db [a-z0-9_-]+-[0-9a-f]{16} [0-9a-f]{40}$' "$work/tag.txt" | head -1)
            [ -n "$line" ] || { echo "git overlay tag malformed" >&2; exit 78; }
            gdb=$(echo "$line" | cut -d' ' -f2)
            grev=$(echo "$line" | cut -d' ' -f3)
            grep -q "#$grev\"\$" Cargo.lock || { echo "git overlay $grev not in Cargo.lock" >&2; exit 78; }
            echo "stage offline Git dependency $gdb $grev" >&2
            db="$CARGO_HOME/git/db/$gdb"
            [ -d "$db" ] || git init -q --bare "$db"
            if ! git -C "$db" cat-file -e "$grev^{commit}" 2>/dev/null; then
                git cat-file blob "$blob" >"$work/git-overlay.pack"
                git -C "$db" index-pack --stdin <"$work/git-overlay.pack" >/dev/null
                git -C "$db" update-ref "refs/heads/citrus-offline-$grev" "$grev"
                git -C "$db" cat-file -e "$grev^{commit}" || exit 78
            fi
            continue
        fi
        grep -qx 'tag citrus-cargo-overlay' "$work/tag.txt" || continue
        echo "stage Cargo.lock registry overlay" >&2
        git cat-file blob "$blob" >"$work/lock-overlay.tgz"
        tar -tzf "$work/lock-overlay.tgz" >"$work/lock-overlay.txt"
        if grep -q '\.\.' "$work/lock-overlay.txt" \
            || grep -Evq '^(cache/index\.crates\.io-1949cf8c6b5b557f/[A-Za-z0-9_.+-]+\.crate|index/index\.crates\.io-1949cf8c6b5b557f/\.cache/[a-z0-9_/-]+)$' "$work/lock-overlay.txt"; then
            echo "Cargo.lock overlay has unexpected paths" >&2
            exit 78
        fi
        mkdir -p "$CARGO_HOME/registry"
        tar -xzf "$work/lock-overlay.tgz" -C "$CARGO_HOME/registry"
    done
fi
# Host tools the system lacks (18.12: Garvis checks failed on /usr/bin/python3 3.9 without
# tomllib and backslash f-strings, and on a missing rg). Home stages one blob named by an
# annotated tag citrus-tools-overlay; only this exact archive is accepted.
tools_overlay=4c1ca0d08cb9e57261108b501c5688a362c1a235a795b0a2202b0aed0ae6c7ca
for tag in $(git cat-file --batch-all-objects --batch-check='%(objecttype) %(objectname)' | sed -n 's/^tag //p'); do
    git cat-file tag "$tag" >"$work/tools-tag.txt"
    grep -qx 'tag citrus-tools-overlay' "$work/tools-tag.txt" || continue
    grep -qx 'type blob' "$work/tools-tag.txt" || continue
    blob=$(sed -n 's/^object \([0-9a-f]\{40\}\)$/\1/p' "$work/tools-tag.txt" | head -1)
    [ -n "$blob" ] || continue
    git cat-file blob "$blob" >"$work/tools.tgz"
    (cd "$work"; echo "$tools_overlay  tools.tgz" | shasum -a 256 -c - >/dev/null) || { echo "tools overlay checksum" >&2; exit 78; }
    echo "stage host tools (Python 3.14, ripgrep)" >&2
    tar -xzf "$work/tools.tgz" -C "$work"
    rm -f "$work/tools.tgz"
    export PATH="$input:$work/tools/bin:$tools/bin:$tools/pnpm:$tools/rust/bin:$tools/pg/bin:$work/xc:/usr/bin:/bin:/usr/sbin:/sbin"
    break
done
# The compiler the snapshot pins. A newer one than the bundled 1.98.1 comes from the signed
# broker (borrowed_toolchain.rs), named here as a "# citrus-toolchain VERSION SHA256" line.
# Without it a Rust check goes back to Home: another compiler would prove nothing.
if [ -f rust-toolchain.toml ]; then
    rust_wanted=$(sed -n 's/^[[:space:]]*channel[[:space:]]*=[[:space:]]*//p' rust-toolchain.toml | sed 's/[[:space:]]*#.*//; s/[[:space:]]*$//' | tr -d "\"'" | head -1)
    rust_dir="${CITRUS_RUST_TOOLCHAINS:-/nonexistent}/$rust_wanted"
    if [[ "$rust_wanted" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] && [ -x "$rust_dir/bin/rustc" ]; then
        echo "stage Rust $rust_wanted" >&2
        export PATH="$rust_dir/bin:$PATH"
    elif [ "$("$tools/rust/bin/rustc" --version | cut -d' ' -f2)" != "$rust_wanted" ]; then
        case "$target" in
            docs.*|ci.*|citrus.plan-tests|game.*|web.*|webapp.*|*.webapp-build|build-android|android-apk) ;;
            *) echo "Rust '$rust_wanted' is not installed here, back to Home" >&2; exit 1 ;;
        esac
    fi
fi
# Exact, read-only host-tool probes. No build flags, credentials, signing
# or device access are inherited from the project or the invoking account.
if [[ "$target" == docs.macbook-xcode-* ]]; then
    echo "stage Xcode probe $target" >&2
    case "$target" in
      docs.macbook-xcode-select) /usr/bin/xcode-select -p ;;
      docs.macbook-xcode-version)
        xcode_version=$(/usr/bin/xcodebuild -version) || exit 78
        printf '%s\n' "$xcode_version"
        grep -Fxq 'Xcode 26.3' <<< "$xcode_version"
        ;;
      docs.macbook-xcode-first-launch) /usr/bin/xcodebuild -checkFirstLaunchStatus ;;
      docs.macbook-xcode-iphoneos)
        sdk=$(/usr/bin/xcrun --sdk iphoneos --show-sdk-path) || exit 78
        /usr/bin/xcrun --sdk iphoneos --show-sdk-version || exit 78
        printf 'int citrus_unsigned(void) { return 0; }\n' >"$work/probe.c"
        /usr/bin/xcrun --sdk iphoneos clang -arch arm64 -isysroot "$sdk" -c \
            "$work/probe.c" -o "$work/probe.o" && test -s "$work/probe.o" || exit 78
        ;;
      *) exit 1 ;;
    esac || exit 78
    exit 0
fi
# The fixed broker already transports verified Git objects. Keep the Godot
# executable outside the project's committed tree and pin it in this signed
# recipe. The native sandbox supplies the only writable directories.
if [[ "$target" == docs.macbook-godot-version || "$target" == docs.macbook-godot-metal || "$target" == game.godot-headless ]]; then
    godot="$work/godot"
    git cat-file blob f78df2c17aa1451d148a60294c45ca888c0fe059 >"$godot"
    (cd "$work"; echo '407664a71b949402b52e5220a9e02c2e9f150ac7e4f2265d260f0c3cbf2483d2  godot' | shasum -a 256 -c -)
    chmod 500 "$godot"
    test "$("$godot" --headless --version)" = 4.7.2.stable.official.ed1daf0bf || exit 78
    case "$target" in
        game.godot-headless)
            "$godot" --headless --path "$PWD" --import || exit 78
            "$godot" --headless --path "$PWD" --script res://tools/test_bout.gd || exit 78
            ;;
        docs.macbook-godot-metal)
            /usr/bin/perl -e 'alarm 45; exec @ARGV or exit 1' "$godot" \
                --display-driver macos --rendering-method mobile --rendering-driver metal \
                --audio-driver Dummy --position -2000,-2000 --resolution 64x64 \
                --path "$PWD" --script res://probe.gd || exit 78
            test -s "$TMPDIR/metal.png" || exit 78
            ;;
    esac
    exit 0
fi
# Connlab has an independent lockfile. Home includes the eleven missing
# checksum-verified crates as an unreferenced blob, outside the source tree.
if [ "$target" = telenok.connlab-unit ]; then
    git cat-file blob ec28c0def36a8c54d0fd3a5fbe4147f3b6a97371 >"$work/connlab.tar"
    (cd "$work"; echo '1bfdc7f67db265280110d0e575e09fd65ca40f5a38ec1832004286ec9a2f7e60  connlab.tar' | shasum -a 256 -c -)
    tar -xf "$work/connlab.tar" -C "$CARGO_HOME"
fi
# Home supplies the standalone macOS arm64 protoc 36.2 outside the tree.
# Bind its bytes to this signed release before letting build scripts use it.
if git cat-file -e 27f049397c135880626b339dfa715d172388b4f2 2>/dev/null; then
    export PROTOC="$work/protoc"
    git cat-file blob 27f049397c135880626b339dfa715d172388b4f2 >"$PROTOC"
    (cd "$work"; echo '765ccb18be73e565bfc3e2ad94e85039ca28f928b3e62b487e51b7b8fdf1dcfb  protoc' | shasum -a 256 -c -)
    chmod 500 "$PROTOC"
fi
"$CITRUS_BIN" --version | grep -F "$pin" >/dev/null
# Telenok Android (borrowed_android.rs). The broker passes the persistent build
# directory only for these checks and only with native/android/ready installed.
# Home binds one annotated tag to this snapshot: its tree lists the submodule
# trees, the build config and, for an integrator build, the mthell library.
android=
if [ "$target" = build-android ] || [ "$target" = android-apk ]; then
    android="${CITRUS_ANDROID_CACHE:-}"
    [ -n "$android" ] && [ -d "$android" ] && [ -f "$tools/android/ready" ] || exit 1
    # /usr/bin/git is the xcrun shim: in this sandbox it cannot write its cache under
    # /var/folders and floods the log on every call (14.12). Call the developer git itself.
    for real in /Library/Developer/CommandLineTools/usr/bin/git /Applications/Xcode.app/Contents/Developer/usr/bin/git; do
        if [ -x "$real" ]; then
            mkdir -p "$work/bin"
            printf '#!/bin/sh\nexec %s "$@"\n' "$real" >"$work/bin/git"
            chmod 500 "$work/bin/git"
            export PATH="$work/bin:$PATH"
            break
        fi
    done
    exec 9>"$android/.lock"
    /usr/bin/perl -e 'use Fcntl ":flock"; open(my $f, ">&=", 9) or exit 1; flock($f, LOCK_EX|LOCK_NB) or exit 1'
    echo "stage Android inputs" >&2
    tag=$(git cat-file --batch-all-objects --batch-check='%(objecttype) %(objectname)' | awk '$1=="tag" {print $2}')
    [ "$(printf '%s\n' "$tag" | grep -c .)" = 1 ] || exit 1
    git cat-file tag "$tag" >"$work/android.tag"
    test "$(sed -n 's/^tag //p' "$work/android.tag")" = citrus-android-inputs
    test "$(sed -n 's/^type //p' "$work/android.tag")" = tree
    grep -Fxq "snapshot $head" "$work/android.tag"
    inputs=$(sed -n 's/^object //p' "$work/android.tag")
    git cat-file -p "$inputs:telenok-config.properties" >telenok-config.properties
    # Submodule trees, parents before nested ones. Each path is a gitlink of the
    # snapshot or of an already staged submodule.
    git cat-file -p "$inputs:submodules" >"$work/submodules"
    while read -r tree path; do
        [[ "$tree" =~ ^[0-9a-f]{40}$ && "$path" =~ ^[A-Za-z0-9_][A-Za-z0-9_./-]*$ && "$path" != *..* ]] || exit 1
        mkdir -p "$path"
        test -z "$(ls -A "$path")"
        git archive --format=tar "$tree" | tar -xf - -C "$path"
    done <"$work/submodules"
    if git cat-file -e "$inputs:mthell" 2>/dev/null; then
        mkdir "$work/mthell"
        git archive --format=tar "$inputs:mthell" | tar -xf - -C "$work/mthell"
        export TELENOK_MTHELL_PREBUILT="$work/mthell"
    fi
    a="$tools/android"
    # The SDK the build sees: the installed components plus the ones Home stages beside the
    # snapshot (sdk-extra.tar: the rest of Mac Home's build set), cached per content.
    sdk="$a/sdk"
    if git cat-file -e "$inputs:sdk-extra.tar" 2>/dev/null; then
        extra_id=$(git rev-parse "$inputs:sdk-extra.tar")
        extra="$android/sdk-extra/$extra_id"
        if [ ! -f "$extra/.done" ]; then
            rm -rf "$extra"
            mkdir -p "$extra"
            git cat-file blob "$extra_id" | tar -xf - -C "$extra"
            : >"$extra/.done"
        fi
        sdk="$android/sdk"
        rm -rf "$sdk"
        mkdir -p "$sdk/platforms" "$sdk/build-tools" "$sdk/cmake" "$sdk/ndk"
        for part in platforms build-tools cmake ndk; do
            for dir in "$a/sdk/$part"/* "$extra/$part"/*; do
                [ -e "$dir" ] && ln -sfn "$dir" "$sdk/$part/"
            done
        done
        ln -sfn "$a/sdk/licenses" "$sdk/licenses"
        [ ! -d "$extra/platform-tools" ] || ln -sfn "$extra/platform-tools" "$sdk/platform-tools"
    fi
    export JAVA_HOME="$a/jdk" ANDROID_HOME="$sdk" ANDROID_SDK_ROOT="$sdk"
    # build-mac.sh keeps its tree in $android/android-build and Gradle in $android/android-gradle.
    export ANDROID_USER_HOME="$android/user" TELENOK_ANDROID_CACHE="$android"
    gradle_home="$android/android-gradle"
    export TELENOK_ANDROID_HOST=macbook TELENOK_SUBMODULES=staged TELENOK_SYNC=checksum
    export TELENOK_GRADLE_OFFLINE=1 TELENOK_GRADLE_DAEMON=off TELENOK_GRADLE_WORKERS="$CARGO_BUILD_JOBS"
    # Java's own temp dir is outside the sandbox's writable paths. Client and build JVM get the same options,
    # so Gradle builds in this process (nothing may listen on a TCP socket here).
    export TELENOK_GRADLE_CACHE_LIMIT_GB=8 TELENOK_GRADLE_XMX=5g
    # IPv4 sockets: a dual-stack JVM listens on ::ffff:127.0.0.1, which the sandbox's loopback rule
    # does not match on macOS 15 (Gradle daemon listen: Operation not permitted, 14.12).
    # JAVA_TOOL_OPTIONS reaches every JVM: gradlew, its daemon, Kotlin and workers.
    export JAVA_TOOL_OPTIONS="-Djava.net.preferIPv4Stack=true"
    export TELENOK_GRADLE_JVMARGS="-Djava.io.tmpdir=$TMPDIR -Duser.home=$work -Djava.net.preferIPv4Stack=true"
    export GRADLE_OPTS="-Xmx5g -XX:MaxMetaspaceSize=1g $TELENOK_GRADLE_JVMARGS"
    mkdir -p "$ANDROID_USER_HOME" "$gradle_home"
    # The toolchain's Gradle distribution and dependencies, once per installed seed.
    seed=$(cat "$a/gradle-seed.sha256")
    if [ "$(cat "$gradle_home/.seed" 2>/dev/null || true)" != "$seed" ]; then
        echo "stage Gradle seed" >&2
        tar -xf "$a/gradle-seed.tar" -C "$gradle_home"
        printf '%s\n' "$seed" >"$gradle_home/.seed"
    fi
fi
if [ -f vendor/teloxide-core.patch ] && [ -d "$CARGO_HOME" ]; then
    tar -xzf "$tools/vendor.gz"
fi
case "$target" in
    webapp.unit|webapp.types|clyer.webapp-build|kycok.webapp-build)
        # The 12.8.1 build uses TMPDIR for its lock files. Its store and
        # cache live only in this workspace, with no install network access.
        echo "stage offline pnpm dependencies" >&2
        mkdir -p "$work/bin"
        git cat-file blob c35ba30d346b7b8d6873372ef666defbc0ec721e >"$work/bin/pnpm"
        (cd "$work/bin"; echo 'a1867c69e8781e849a28708805db0d5e06c22513a71c94f2e8842e6962519afc  pnpm' | shasum -a 256 -c -)
        chmod 500 "$work/bin/pnpm"
        export PATH="$work/bin:$PATH" PNPM_BINARY="$work/bin/pnpm"
        export pnpm_config_store_dir="$work/store" pnpm_config_offline=true pnpm_config_pm_on_fail=ignore
        export pnpm_config_cache_dir="$work/pnpm-cache"
        (cd "$work"; test "$(pnpm --version)" = 12.8.1)
        node - "$PNPM_BINARY" <<'JS'
const { spawnSync } = require("node:child_process");
const result = spawnSync(process.argv[2], ["--version"], { encoding: "utf8" });
if (result.status !== 0 || result.stdout.trim() !== "12.8.1") {
    console.error("The pinned pnpm executable failed the Node spawn check");
    process.exit(1);
}
JS
        (
            cd web
            lock=$(shasum -a 256 pnpm-lock.yaml | cut -d' ' -f1)
            web_overlay=
            if [ "$lock" != "$(cut -d' ' -f1 "$tools/web.sha256")" ]; then
                # A newer lockfile (23.12): Home stages the difference from the installed archive, one
                # blob named by an annotated tag citrus-web-overlay that carries this lock's sha256.
                for tag in $(git cat-file --batch-all-objects --batch-check='%(objecttype) %(objectname)' | sed -n 's/^tag //p'); do
                    git cat-file tag "$tag" >"$work/web-tag.txt"
                    grep -qx 'tag citrus-web-overlay' "$work/web-tag.txt" && grep -qx "lock $lock" "$work/web-tag.txt" || continue
                    web_overlay=$(sed -n 's/^object \([0-9a-f]\{40\}\)$/\1/p' "$work/web-tag.txt" | head -1)
                    break
                done
                [ -n "$web_overlay" ] || { echo "no web dependencies for lock $lock" >&2; exit 1; }
            fi
            test "$(node -p "require('./package.json').packageManager")" = pnpm@12.8.1
            # A node_modules archive alone does not satisfy a frozen offline
            # install. Surface that failure before reporting a test verdict.
            tar -xf "$tools/web.tar.gz"
            if [ -n "$web_overlay" ]; then
                echo "stage web dependency overlay" >&2
                git cat-file blob "$web_overlay" >"$work/web-overlay.tgz"
                tar -tzf "$work/web-overlay.tgz" >"$work/web-overlay.txt"
                tar -xzOf "$work/web-overlay.tgz" node_modules/.citrus-remove >"$work/web-remove.txt"
                if cat "$work/web-overlay.txt" "$work/web-remove.txt" | grep -Ev '^((apps|packages)/[a-z0-9-]+/)?node_modules/.' | grep -q . ||
                    cat "$work/web-overlay.txt" "$work/web-remove.txt" | grep -Eq '(^|/)\.\.(/|$)'; then
                    echo "web overlay has unexpected paths" >&2
                    exit 1
                fi
                tr '\n' '\0' <"$work/web-remove.txt" | xargs -0 rm -f --
                tar -xzf "$work/web-overlay.tgz"
                # pnpm's record that this very lockfile passed its supply-chain policy on Home.
                mkdir -p "$work/pnpm-cache"
                mv node_modules/.citrus-verified "$work/pnpm-cache/lockfile-verified.jsonl"
                rm -f node_modules/.citrus-remove
            fi
            sed -i '' "s|^[[:space:]]*\"storeDir\":.*|  \"storeDir\": \"$work/store/v11\",|" node_modules/.modules.yaml
            pnpm install --frozen-lockfile --offline
        )
        ;;
esac
export PGHOST="$work/db" PGUSER=postgres PGDATABASE=postgres LC_ALL=C
echo "stage native PostgreSQL" >&2
# 17.12: a lease stop kills the job's PostgreSQL without shutdown, and each one left its
# System V segment behind (macOS kern.sysv.shmmni=32). Once the table filled, every
# MacBook job failed at initdb with "could not create shared memory segment: No space
# left on device" and went back to Home. A segment of this user that no process has
# attached is such a leftover; a live postmaster of another lane keeps its own attached.
me=$(id -un)
for id in $(ipcs -m -o 2>/dev/null | awk -v me="$me" '$1=="m" && $5==me && $7=="0" {print $2}'); do
    ipcrm -m "$id" 2>/dev/null || true
done
mkdir "$PGHOST"
initdb -D "$work/pg" -A trust --no-sync --no-locale -E UTF8 -U postgres >"$work/init.log"
postgres -D "$work/pg" -h '' -k "$PGHOST" -F >"$work/pg.log" 2>&1 &
pg=$!
trap 'kill -INT "$pg" 2>/dev/null || true; wait "$pg" || true' EXIT
for i in {1..100}; do
    [ ! -S "$PGHOST/.s.PGSQL.5432" ] || break
    kill -0 "$pg" || { tail "$work/pg.log" >&2; exit 1; }
    sleep .1
done
export CITRUS_STATE="host=$PGHOST user=postgres dbname=postgres sslmode=disable"
export CITRUS_TEST_STATE="$CITRUS_STATE" GARVIS_TEST_DATABASE_URL="postgresql://postgres@localhost/postgres?host=$PGHOST"
args=(run --local --force --text --jobs 1)
[ -z "$profile" ] || args+=(--profile "$profile")

# Exit 78 is reserved for a completed failed target. The trusted broker
# handles a signal, missing tool or incomplete run as an interrupted lease.
echo "stage run $target" >&2
status=0
"$CITRUS_BIN" "${args[@]}" "$target" 2>&1 |
    tee "$work/protocol" |
    awk '/^CITRUS_(BEGIN|STAGE|TARGET)( |$)/ { print; fflush() }' >&2 || status=${PIPESTATUS[0]}
result=$(awk -v target="$target" '
    $1=="CITRUS_TARGET" && $2=="target=" target {
        if ($3=="status=PASS" || $3=="status=FAIL") result=$3
    }
    END { print result }
' "$work/protocol")
if [ "$status" = 0 ] && [ "$result" = status=PASS ]; then
    if [ -n "$android" ]; then
        # The broker holds this file open and uploads exactly its bytes.
        apks=(telenok/out/citrus/*.apk)
        [ "${#apks[@]}" = 1 ] && [ -f "${apks[0]}" ] || exit 1
        cat "${apks[0]}" >"$work/android.apk"
    fi
    exit 0
fi
if [ "$status" -gt 0 ] && [ "$status" -lt 126 ] && [ "$result" = status=FAIL ] &&
   grep -Fxq "CITRUS_BEGIN target=$target" "$work/protocol"; then
    tail -40 "$work/protocol" >&2
    exit 78
fi
echo "Citrus returned $status without a completed verdict for $target" >&2
tail -40 "$work/protocol" >&2
exit 1
