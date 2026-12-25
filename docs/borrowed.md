# A borrowed Mac

A borrowed Mac pulls approved checks from a Home pool. It never accepts
connections. Install scripts/borrowed/pool.sql once as the administrator of an
existing v12 pool, set a unique SCRAM password out of band and require TLS in
pg_hba.conf. Keep the listener on loopback. On Home forward PostgreSQL TLS only for the current peer of the pinned
LAN registration service.
Test the role with `citrus pool borrowed --check` and the private CA in
CITRUS_POOL_CA. The connection string belongs in the agent account's private
.config/citrus/pool file. Keep all other pool credentials off the laptop.

A requester using this revision offers only targets with explicit borrowed
metadata, no resources, outputs, prepare commands or extra environment and one
fixed command. Home must also authorize the repository and input paths. Example
for a trusted repository whose branches may run build scripts

```sql
insert into borrowed.policy values
('git@github.com:deknowny/citrus.git', 'rust-check',
 '{cargo,check,--locked,--bins}',
 '{Cargo.toml,Cargo.lock,build.rs,src,scripts/borrowed/check.sb,scripts/agent-shim.sh,scripts/agent-path.zsh}');
```

The check must also run on an ordinary agent. Only the borrowed slot uses the
offline SDK and explicit snapshot. No Git transport or machine overlays. Pool
release priorities, outputs, signing and arbitrary scripts are excluded.
The laptop reads only the two RPCs and the selected CAS exports. A stopped
or unsuccessful attempt hands the lease back once. A missing heartbeat uses
the pool's ordinary 60-second timeout. Test the extension with test.sql on a
clean v12 test database without active agents.

For the native bundle run `citrus pool borrowed --share 13 --slots 3` under a separate non-admin account
with launchd ProcessType Standard, Nice 20 and LowPriorityIO. Install probe.m as a compiled sibling named probe, a Rust toolchain
in sdk, a locked vendor tree in vendor, and mount a bounded APFS cache at
$HOME/cache. A separate service registers with Home over TLS every 15 seconds.
Only an authenticated response refreshes the registration timestamp. A failed
request clears it. The probe rejects timestamps older than 25 seconds or
from before the last wake. The menu controls pause independently.
Missing or stale signals, a closed lid, a pause file or serious thermal
pressure stop work. The broker offers eight jobs and a 14 GiB RSS budget during use,
and thirteen jobs and 18 GiB after ten idle minutes with light owner CPU load.
The broker holds new claims after the console user's processes have used more than
4.5 cores for 45 seconds. The battery charge sets the budget whether or not the
adapter is connected (owner, hub 23309). At FULL percent and above the budget above
applies. From LOW to FULL-1 percent the probe offers six jobs in one slot, below LOW
two jobs in one slot. Home gives heavy checks only to eight or more jobs.
/Library/CitrusBorrowed/control/battery holds "FULL LOW", by default "50 30".
A missing file means the defaults. An invalid file blocks work as battery-settings.
CITRUS_BATTERY_MIN_PERCENT and CITRUS_BATTERY_CORE_PERCENT remain in limits for
installed updaters and have no effect. Apply trust.sql and then native.sql before updating the worker.
During active use two slots each get four jobs. When idle the
third gets five. Below FULL only the first slot runs. A reduction
returns excess leases to Home. A claimed Android job runs alone and keeps its
parallelism across owner CPU, idle and battery budget changes while the fixed
safety checks allow it. The fixed probe sums RSS for the service UID, including
detached daemons. It compares available readings with the memory cap and logs
the measured total and cap when the guard state changes. A missing reading
holds new claims and leaves current leases running.
Every slot uses one TLS connection, reports its own heartbeat, and has a
separate verified input cache. Run test-native.sql on an isolated test pool. These are parallelism and sampled
memory budgets, not CPU affinity or a hard limit on instantaneous allocations.

For a trusted deterministic step, run `citrus cache step --publish-pool` with
its usual inputs and command on Home. Only the chosen result and its reachable
blobs are published. Never publish credentials. A borrowed worker automatically
uses `--from-pool` after a local miss and verifies the result before reuse.
Toolchain, command, input paths and Citrus build must match. A stale dependency
bundle or cache miss cannot turn a failed check into a successful one.

## Signed broker and worker updates

Apply releases.sql on Home. A trusted publisher runs `citrus pool publish`
for a clean macos-aarch64 build and signs a versioned manifest covering the
exact binary, compiled condition probe, limits and native.sh. Keep the private
key off the pool. Publish the channel row atomically. The borrowed role can
read the current head through three functions and has no access to the
binaries table or any signing key.

The launchd service always runs as the non-admin user. The broker owns TLS,
registration checks, resource ceilings and the task sandbox profiles. When it
authenticates a new generation the broker drains leases. On restart the fixed launcher
uses `citrus pool fetch latest DIR --borrowed` for untrusted bytes, verifies the
signature with its installed public key and checks each digest. The new worker
and probe must start in their sandboxes within a shared 60 seconds. Only then
does an atomic pointer change activate the release. A failed trial retains
the active version. A fresh generation is required to retry a rejected build.

Run the mutable worker in the task sandbox with no access to the pool,
the owner's home or remote networking. It receives a ticket-scoped snapshot,
a pinned executor and an isolated PostgreSQL instance. The condition sandbox
has no external network or file writes. A `CITRUS_MACBOOK_V1` manifest authorizes
a sandboxed worker and condition only.

Install the root-owned launcher with `launch_broker` support once. A
`CITRUS_MACBOOK_BROKER_V2` manifest authorizes the broker binary and its matching
probe in addition to the worker. After verification the launcher execs that
broker under the same service UID. It keeps the installation directory for
the public key, controls and tools. A broker that exits before recording
readiness leaves a pending generation. On the next launch, KeepAlive starts
the previous verified release and records the failed generation as rejected.

What the channel cannot do, so what still needs an administrator on the laptop:

| Installed by root, out of the channel's reach | Why |
| --- | --- |
| `agent`, `update.sh`, the launchd plists | they verify the signature and hold the ceilings of slots, jobs and memory |
| `release.pem`, the pool credentials, `register` | who is trusted |
| `condition.sb` and the installed copy of `native.sb` | the readiness check of a new generation runs inside them |
| the bundled tools in `native/` | newer ones come beside a snapshot, as an overlay; Rust comes with the signed script |

The profile a check itself runs in is compiled into the broker, so a signed V2 generation can
change what checks reach, within the rights of `citrus`. A signed broker runs as `citrus`: no administrator, no sudo, no access to the owner's home.
Whoever holds the signing key can run code as that user, so the key stays on Home, readable
by its owner alone.

### A newer Rust

`native.sh` runs the compiler that `rust-toolchain.toml` of the snapshot names. The bundled one
serves its own version. Another one arrives without an administrator:

1. `scripts/borrowed/make-toolchain.sh 1.101.0 rust.tar.xz` packs it from Home and prints a line.
2. Insert the archive into `borrowed.toolchains` (toolchains.sql) under the printed digest.
3. Put the line into `native.sh` and publish a signed V2 generation.

The broker first removes versions the signed script no longer names. Then, beside the jobs, it
downloads the archives, checks each digest and unpacks them into `toolchains/VERSION`, which
jobs can only read. A failed or hanging download is tried again after five minutes. Until a
version is there, the Rust checks that need it go back to Home.

### Android preflight on Home

Run the local arm64 build from the clean candidate worktree in the `heavy`
lane. Keep GitHub CI running in parallel.

```sh
citrus lane run heavy --local -- /bin/bash scripts/borrowed/build-broker-local.sh /absolute/candidate /absolute/cargo-target
```

Run `scripts/borrowed/replay-android.py` through the same lane using the source
run ID, its staged pack, pinned executor and the MacBook tool `VERSIONS` file.
Provide a schema-only dump of the Home `citrus` schema, prepared native tools,
and the local candidate binary and probe. The replay starts an isolated
TLS pool with a private socket, offers the exact snapshot and runs the actual
broker for the `apk` profile. The service UID must differ from the console UID.
Home's power, lid and resource checks also apply. The test refreshes the
registration file against its local fixture.

Publish the V2 generation with Home's `publish.py --broker`, supplying the
tested binary, probe and `passed.json` from the replay. The publisher checks the
hashes of both binaries before signing. Keep the candidate build time, the
replay time, the published generation and its first successful MacBook run to
measure the update cycle.

## Availability and measurements

Home calls `borrowed.prefer_native()` periodically before and after staging.
The pool administrator grants a capability label per exact repository and
check in borrowed.admissions after a verified pass. Both claiming and reserving
require an admission. An ordinary MacBook failure removes that admission,
records the attempt in borrowed.unreliable and requeues the same check for
machome. A diagnostic using a local-only snapshot keeps its own verdict.
Limit reservation
to free slots and restore the original requirements on claim. A subsequent
sweep releases unused preferences once 25 seconds have elapsed or the laptop
has become unavailable. Keep this sweep active while preferences exist.

Apply cpu.sql for optional authenticated registration samples. Send one
X-Citrus-CPU header with the service UID's sampled CPU percent divided by the
machine CPU count. Do not send process identifiers, arguments or names.
The CLI treats borrowed readings older than 40 seconds as unavailable.
Older fixed registration clients send no metric. A signed task update cannot
modify those clients. Slot occupancy comes from leases and measures a
different quantity.
