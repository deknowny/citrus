#!/bin/bash
set -euo pipefail
umask 077
work=${1:?empty test directory}
mkdir "$work"
r="$work/root"
export HOME="$work/data"
store="$HOME/releases"
mkdir -p "$r" "$store/1" "$store/2" "$store/3"
source_dir=$(cd "$(dirname "$0")" && pwd)
. "$source_dir/update.sh"
/usr/bin/openssl ecparam -name prime256v1 -genkey -noout -out "$work/key.pem"
/usr/bin/openssl ec -in "$work/key.pem" -pubout -out "$r/release.pem" 2>/dev/null
/usr/bin/clang -Wall -Werror -x c -o "$work/stub" - <<'C'
#include <string.h>
int main(int argc, char **argv) { return argc == 2 && strcmp(argv[1], "registered") == 0; }
C
/usr/bin/codesign -f -s - "$work/stub"
cp "$work/stub" "$r/probe"

make_release() (
    local gen=$1 tag=$2
    cd "$store/$gen"
    cp "$work/stub" citrus
    cp "$work/stub" probe
    cp "$source_dir/limits" .
    cp "$source_dir/native.sh" .
    printf '%s %s %040d\n' "$tag" "$gen" "$gen" >manifest
    shasum -a 256 citrus probe limits native.sh >>manifest
    /usr/bin/openssl dgst -sha256 -sign "$work/key.pem" -out signature manifest
)

make_release 1 CITRUS_MACBOOK_V1
make_release 2 CITRUS_MACBOOK_BROKER_V2
make_release 3 CITRUS_MACBOOK_BROKER_V2
printf '\n' >>"$store/3/native.sh"
verify_release "$store/1" 1
verify_release "$store/2" 2
if verify_release "$store/3" 3; then exit 1; fi
record previous 1
record current 2
(launch_broker)
[ "$(number broker-pending)" = 2 ]
select_worker
[ "$(number rejected)" = 2 ]
[ "$(number current)" = 1 ]
echo 'Signature and failed broker startup rollback passed'
