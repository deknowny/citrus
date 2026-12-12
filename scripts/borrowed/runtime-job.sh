#!/bin/bash
set -euo pipefail
umask 077
head=$1 pin=$2 target=$3 profile=$4 jobs=$5
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"
# The broker writes exactly these inputs. The guest has no host checkout.
tar -xf - tree.pack citrus assets.tar
chmod 500 "$work/citrus"
mkdir "$work/tree"
cd "$work/tree"
git init -q
git index-pack --stdin <"$work/tree.pack" >/dev/null
printf '%s\n' "$head" >.git/shallow
git update-ref --no-deref HEAD "$head"
git read-tree -mu HEAD
test "$(git rev-parse HEAD)" = "$head"

# assets.tar is staged by Mac Home for this job and contains a runner image
# and test service images with their recipe tags.
docker load -i "$work/assets.tar"
state=$(docker run --rm --detach --network host --pull never \
    -e POSTGRES_PASSWORD=citrus-test citrus/borrowed-postgres:arm64 \
    -c listen_addresses=127.0.0.1 -c port=55439)
for attempt in {1..60}; do
    if docker exec "$state" pg_isready -h 127.0.0.1 -p 55439 -q; then break; fi
    [ "$attempt" -lt 60 ] || { docker logs "$state"; exit 1; }
    sleep 1
done
export CITRUS_STATE=postgresql://postgres:citrus-test@127.0.0.1:55439/postgres?sslmode=disable
export CITRUS_TEST_STATE="$CITRUS_STATE"
export CITRUS_BIN="$work/citrus" CITRUS_NO_PIN=1 CITRUS_AGENT=pool:macbook CITRUS_PROTOCOL=1
export CITRUS_POOL= CITRUS_AGENT_POOL= CITRUS_POOL_SHARE="$jobs"
export CARGO_BUILD_JOBS="$jobs" RAYON_NUM_THREADS="$jobs" RUST_TEST_THREADS="$jobs"
export CITRUS_POOL_RUN="borrowed-vm-$$"
"$CITRUS_BIN" --version | grep -F "$pin" >/dev/null
args=(run --local --force --text --jobs 1)
[ -z "$profile" ] || args+=(--profile "$profile")
status=0
docker run --rm --init --cpus "$jobs" --network host --pull never \
    --mount "type=bind,src=$work/tree,dst=$work/tree" \
    --mount "type=bind,src=$CITRUS_BIN,dst=/usr/local/bin/citrus,ro" \
    --mount type=bind,src=/run/docker.sock,dst=/var/run/docker.sock \
    -e CITRUS_STATE -e CITRUS_TEST_STATE -e CITRUS_BIN=/usr/local/bin/citrus -e CITRUS_PROTOCOL -e CITRUS_NO_PIN -e CITRUS_AGENT -e CITRUS_POOL \
    -e CITRUS_POOL_SHARE -e CITRUS_POOL_RUN -e RAYON_NUM_THREADS -e RUST_TEST_THREADS -e CARGO_BUILD_JOBS \
    --workdir "$work/tree" citrus/borrowed-runner:arm64 \
    /usr/local/bin/citrus "${args[@]}" "$target" >"$work/protocol" 2>&1 || status=$?
tail -40 "$work/protocol"
if [ "$status" = 0 ] && grep -Fq "CITRUS_TARGET target=$target status=PASS " "$work/protocol"; then exit 0; fi
if [ "$status" -gt 0 ] && [ "$status" -lt 126 ] &&
    grep -Fxq "CITRUS_BEGIN target=$target" "$work/protocol" &&
    grep -Fq "CITRUS_TARGET target=$target status=FAIL " "$work/protocol"; then
    exit 78
fi
exit 1
