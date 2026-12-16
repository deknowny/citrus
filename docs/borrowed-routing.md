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
