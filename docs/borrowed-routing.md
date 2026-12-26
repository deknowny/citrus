# Borrowed MacBook routing

The borrowed MacBook takes checks through `borrowed.take_slot` in the pool database;
`borrowed.prefer_native` reserves a queued check for a free MacBook slot (adds the
`borrowed` requirement for 90 s, Mac Home lacks that label). `scripts/borrowed/routing.sql`
is the source of these two functions, the 40-minute result window of `borrowed.report`,
and the Garvis admissions. Apply it with
`psql -v ON_ERROR_STOP=1 -1 -f scripts/borrowed/routing.sql` against the pool.

A check reaches the MacBook only when all of these hold:

- Home staged an offer for it (`stage-native.py`: source pack, pinned Citrus, hRust and
  registry overlay, PostgreSQL clients);
- `borrowed.admissions` lists the repository and check with a label the MacBook has;
- the run's priority is not the legacy release value 20, and an image run is not a `.db` check;
- no earlier MacBook attempt of the same job failed (`borrowed.unreliable`).

A MacBook failure re-queues the job for Mac Home; a Home pass of it revokes the
admission (`revoke_on_home_pass`). So a check that breaks offline drops out of the
MacBook's list by itself, and comes back only through routing.sql.

16.12: the MacBook idled while Mac Home queued cargo and heavy checks for 40+ minutes.
Causes: `prefer_native` reserved only priority < 50 work, `take_slot` admitted
priority 50 runs for four named checks only, and every Garvis Rust check failed
offline (Garvis main lost `scripts/native-test-cargo.py`, the hRust seed), so Home
re-ran them and the admissions were revoked one by one. The signed recipe
(`scripts/borrowed/native.sh`, generation 1797414187096) now seeds hRust and the
overlay itself; routing.sql restores the admissions and lifts the priority limits.
Web checks stay on Home (the offline pnpm store lacks registry metadata), as do
checks needing Python 3.11 (`tomllib`; the sandbox has only the system 3.9).

16.12 day: the MacBook idled again beside 15 queued checks. Causes and fixes:

- A branch bumped `libsqlite3-sys`/`sqlx`; every Garvis Rust check failed offline on the
  MacBook ("failed to download … --offline"), Home passed them and five admissions were
  revoked. Home's `stage-native.py` now packs the registry crates of the run's own
  `Cargo.lock` that the toolchain's `cargo.tar` lacks (sha256 equal to the lock's checksum)
  under the annotated tag `citrus-cargo-overlay`; `native.sh` (branch
  `codex/borrowed-macbook`, generation 1797422977991) unpacks it after checking every path.
  When Home lacks a crate too, the run gets no offer, so it never fails on the MacBook.
- Citrus runs pinned to the build Home's agent runs (c2fde41) had no macOS binary in
  `citrus.binaries`, so `stage()` skipped them silently. Home now publishes its own
  installed build of the pin (`~/.local/lib/citrus/<pin>/citrus`, version checked).
- `confvpn.unit` needs `kubectl` like `lattevpn.unit`; Home stages it for both.
- Checks that need the docker service or a linux agent (Docker-era definitions on main:
  `mt3s.deploy`, `backuper.dockerfile`, `clyer.db`) are closed at once as failed with the
  reason, since no pool host runs Docker or Linux (OD-418), instead of waiting 30 minutes.
- `take_slot` gives the MacBook's slots to Rust, database and Android work before light
  `borrowed` checks of the same priority; four Python-3.9-safe checks are admitted.
- Home's `stage-native.py` deleted unreferenced packs inside its lock-74658 transaction; after
  an 800 MB APK pack the delete took 8 s, every MacBook `report_slot` waiting on that lock hit
  the 5 s statement timeout of `citrus_borrowed`, and the running checks were returned to the
  queue (`prepare database-error`, `executor return`). The pack delete now runs outside the lock.

16.12 evening: `mthell.unit` and `mthell.relay-unit` went to Mac Home (load 11) while the
MacBook was ready at load 0.1. Causes and fixes:

- Home claims a new job 0.1–0.3 s after its insert; the stager offers a MacBook pack only on
  its next 30 s pass, so `prefer_native` never saw these jobs queued. The trigger
  `borrowed_hold_new` (`routing.sql`) now reserves an admitted cargo/heavy job for a free
  MacBook slot at insert, for 150 s; `prefer_native` releases it as before, and the stager
  releases it at once when it cannot build the pack.
- A branch pinned Git dependencies (`zray`, `rock`, `claude-browser-tls`); `mthell.unit`
  failed offline on the MacBook ("can't checkout … offline mode"), Home passed it, and the
  admission was revoked. Home now packs each such commit from its own Cargo git database
  under the tag `citrus-git-overlay`; `native.sh` (generation 1797441791941) loads it into
  `$CARGO_HOME/git/db` after checking that `Cargo.lock` pins that commit. Cargo also checks
  out every submodule of a Git dependency (rock: 1.2–3.3 GB under `vendor/`), so a commit
  with `.gitmodules` gets no offer and runs on Home, without a MacBook failure or a revoked
  admission; zray/rock of `claude-browser-tls` stay on Home for that reason.

21.12: the MacBook sat at load 0.0 with no checks while Mac Home ran four at load 44–136
(`rustc` runnable at 0 % CPU: the agent is a background job, a booting simulator outranks it).
`scripts/borrowed/idle.sql` (apply after `routing.sql`) holds the fixes; its scenarios are in
`scripts/borrowed/idle_test.sql`:

- Holds counted only free MacBook slots, so Home claimed everything that arrived while both
  were busy, and the MacBook then had nothing to take. While Home is hot (1-minute load over
  1.5 per CPU, `borrowed.home_hot`) up to `2 * slots` more admitted cargo/heavy checks wait for
  the MacBook, at most 10 minutes; they go to Home sooner when it cools or the MacBook leaves.
- One lost lease used up a check's only MacBook attempt: a heartbeat gap of 45 s on a hot Home
  returned `lane.offload`, whose `borrowed` label no other machine has, and its agent waited
  1 h 42 min for nobody. The lease is now 120 s, a returned check gets one more ticket, and
  after a second return a MacBook-only check ends as cancelled (the caller runs it locally).
- `rust.fmt`, `docs.lint` and `docs.features` failures on the MacBook are final: Home had failed
  all 26 of them too (13–21.12). Compiled and database checks still get Home's second opinion.
- 23.12, issue 155: two more failures are final. `lint` of Citrus itself (Home failed all 9
  finished repeats), and any check whose `borrowed` label the project declared: the repeat
  used to drop the label and land on Home. Clippy of the products keeps its second opinion:
  Home passed one of the two repeats of `userbot.clippy` and of `misc.clippy`.
- `telenok.server` got its admission back: its three strikes of 18.12 were zray's submodules.
  They were still there at 22:38 on 21.12, in `telenok/server/Cargo.lock`, not the root one. The
  stager now reads that lockfile too (`OWN_LOCKS` in stage-native.py) and leaves the check on Home
  while it needs a commit or a crate the packed Cargo cache does not have.

Not covered: a check Home has already claimed stays there, however starved. `settle` in
`src/pool.rs` writes a result without checking who holds the claim, so a takeover needs that
guard and a kill of the old executor first.

26.12: the checks a release waited for stood at the end of the MacBook's queue from 19:23 to
19:50. Their run had priority 50, runs raised by hand had up to 99, and `borrowed_hold_new`
knew a release only by the old mark 20. A release's pool run now has priority 1000
(`lanes::RELEASE_GATE`), and `idle.sql` reserves none of its checks for the MacBook, neither at
insert nor in `prefer_native`; a free MacBook still takes them. It passes over 50 as well, which
releases of an older Citrus use.
