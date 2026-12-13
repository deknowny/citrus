#!/bin/bash
# A Docker check on the owner's Docker Desktop. The broker runs this in
# runtime-docker.sb with DOCKER_HOST at the relay, in a work directory under
# /private/tmp that Docker Desktop shares and that the owner's file server may read.
# Every Docker call carries the job token (DOCKER_CONFIG) and passes the relay's
# filter: binds only inside this directory, no host network or privileges.
# The runner reaches Docker only through the relay's loopback port.
set -euo pipefail
umask 022
head=$1 pin=$2 target=$3 profile=$4 jobs=$5 ticket=$6 input=$7
work=$PWD
label=(--label "citrus.borrowed.ticket=$ticket")
net="citrus-$ticket"
mkdir "$work/tree"
cd "$work/tree"
git init -q
git index-pack --stdin <"$input/tree.pack" >/dev/null
printf '%s\n' "$head" >.git/shallow
git update-ref --no-deref HEAD "$head"
git read-tree -mu HEAD
test "$(git rev-parse HEAD)" = "$head"
# assets.tar is staged by Mac Home for this job and contains a runner image
# and test service images with their recipe tags.
docker load -i "$input/assets.tar" >/dev/null
docker run --rm "${label[@]}" --network none --pull never \
    --mount "type=bind,src=$work/citrus,dst=/usr/local/bin/citrus,ro" \
    citrus/borrowed-runner:arm64 /usr/local/bin/citrus --version | grep -F "$pin" >/dev/null
docker network create "${label[@]}" "$net" >/dev/null
state=$(docker run --rm --detach "${label[@]}" --network "$net" --network-alias citrus-state --pull never \
    -e POSTGRES_PASSWORD=citrus-test citrus/borrowed-postgres:arm64 -c port=55439)
trap 'docker rm -f "$state" >/dev/null 2>&1 || true; docker network rm "$net" >/dev/null 2>&1 || true' EXIT
for attempt in {1..60}; do
    if docker exec "$state" pg_isready -h 127.0.0.1 -p 55439 -q; then break; fi
    [ "$attempt" -lt 60 ] || { docker logs "$state"; exit 1; }
    sleep 1
done
export CITRUS_STATE=postgresql://postgres:citrus-test@citrus-state:55439/postgres?sslmode=disable
export CITRUS_TEST_STATE="$CITRUS_STATE"
export CITRUS_BIN=/usr/local/bin/citrus CITRUS_NO_PIN=1 CITRUS_AGENT=pool:macbook CITRUS_PROTOCOL=1
export CITRUS_POOL= CITRUS_AGENT_POOL= CITRUS_POOL_SHARE="$jobs"
export CARGO_BUILD_JOBS="$jobs" RAYON_NUM_THREADS="$jobs" RUST_TEST_THREADS="$jobs"
export CITRUS_POOL_RUN="borrowed-docker-$$"
args=(run --local --force --text --jobs 1)
[ -z "$profile" ] || args+=(--profile "$profile")
status=0
docker run --rm --init "${label[@]}" --cpus "$jobs" --network "$net" --pull never \
    --add-host host.docker.internal:host-gateway \
    --mount "type=bind,src=$work/tree,dst=$work/tree" \
    --mount "type=bind,src=$work/citrus,dst=/usr/local/bin/citrus,ro" \
    --mount "type=bind,src=$work/docker-config,dst=/citrus-docker-config,ro" \
    -e "DOCKER_HOST=$CITRUS_DOCKER_TCP" -e DOCKER_CONFIG=/citrus-docker-config -e CITRUS_STATE -e CITRUS_TEST_STATE -e CITRUS_BIN -e CITRUS_PROTOCOL -e CITRUS_NO_PIN -e CITRUS_AGENT -e CITRUS_POOL \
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
