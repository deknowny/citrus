# Configuration

A project describes itself in `citrus.ci` at the repository root, or, when
it grows, in `.citrus/*.ci`: `.citrus/project.ci` for shared settings and one
file per product. The language — items, attributes, conditions, commands,
types — is described in [design/language.md](design/language.md); this page
is a whole configuration at a glance and how Citrus uses it. Unknown items,
attributes and names are errors with a suggestion. `citrus check` validates
the configuration; `citrus doctor` checks it against the repository.

```rust
#![citrus(2)]
#![main("origin/main")]                 // "changed" is measured from the fork point with this ref
#![toolchain("rust-toolchain.toml")]    // files every check's fingerprint depends on
#![signals(cmd!("scripts/classify"))]   // prints SIGNAL, CLAIM and OWN lines (docs/design/planner.md)
#![after_merge(cmd!("scripts/after-merge {{before}}"))]   // after `citrus integrate` merged
#![logs(".validation/logs")]            // run logs in the tree (default: .git/citrus/logs)
#![receipts("citrus/receipts")]         // PASS receipts, relative to the Git directory
#![cache(false)]                        // reuse a pass only where a check or group says #[cache]
#![runner(cmd!("make remote-check"), status = cmd!("make builders-status"))]
#![label("scope-api", only(api))]
#![command("release", "make deploy", "Roll out the verified release")]

/// Fast checks read committed SQLx metadata.
#[env(SQLX_OFFLINE = "true")]
profile fast;

profile e2e;

/// PostgreSQL for the e2e checks.
service database {
    start { run!("docker compose up -d postgres")?; }
    ready { std::wait::tcp("localhost:5432", 60s)?; }
}

/// Headless browsers; at most two at a time.
#[limit(2)]
service browser;

/// The API.
#[paths(std::paths::cargo("api") + ["migrations/**"])]
#[env(RUST_LOG = "warn")]
group api {
    check unit {
        run!("cargo test --locked -p api")?;
    }

    #[profile(e2e)]
    #[needs(database)]
    check database {
        run!("make test-api-db")?;
    }
}

#[paths("**/*.md")]
check links {
    std::docs::check_links("**/*.md")?;
}

/// Start the database and apply migrations.
task seed_db {
    run!("docker compose up -d db")?;
    std::wait::tcp("localhost:5432", 60s)?;
    run!("make migrate")?;
}
```

Releases, artifacts and environments: docs/releases.md and
docs/design/declarative.md.

## Configuration in hrust

Citrus loads a root `citrus.hrs` when the repository has neither a root
`citrus.ci` nor split `.citrus/*.ci` configuration. The hrust `main` function
registers declarations. Citrus runs check and service commands during execution.

- `ci::profile(name)` declares a profile. The first declared profile is the
  default. Use `ci::in_profile(check_or_group, profile)` to assign a check or
  group. A check with explicit profiles overrides its group's profiles.
  `ci::env(handle, key, value)` sets environment for a profile, group or check.
- `ci::reads(check_or_group, globs)` adds fingerprint inputs without selecting
  checks. `ci::default_cache(enabled)` sets the project default.
  `ci::cache(check_or_group, enabled)` overrides it. A check inherits its
  group's setting when it omits its own. Input caching requires known inputs.
- `ci::service(name)` declares a service. Attach it with
  `ci::needs(check_or_group, service)`. Register static command strings with
  `ci::start(service, command)`, `ci::ready(service, command)` and
  `ci::stop(service, command)`. Commands within a phase run in registration
  order. `ci::limit(service, count)` limits concurrent checks using the
  service on a local runner, and `ci::requires(service, labels)` declares
  pool agent labels.
- `ci::private(globs)` excludes matching paths from pool snapshots.
- `ci::lane(policy_json)` declares a resource lane. The JSON object takes
  `name`, `capacity`, and optional `ttl` (seconds), `about`, `legacy_lock`,
  and `legacy_priority`.

See the [Make example](../examples/make/citrus.hrs) for `run!` and the
[profile and service example](../examples/profiled/citrus.hrs) for profiles and lifecycle commands.

## Values Citrus fills in

`{{before}}` in `#![after_merge]` (the commit before a merge), and in
artifacts and environments `{{release}}`, `{{artifact}}`, `{{key}}`,
`{{tag}}`, `{{short}}`, `{{commit}}`: values Citrus knows only while running,
written with double braces so the language leaves them as text. Release
steps get them as `r: Release` instead.

The runner gets `CITRUS_CHECKS`, the path of a JSON file with the declared
checks (docs/manifest.md), so it never parses the configuration.

## Choosing local or remote

`citrus run` without flags runs locally when it was given check names, when
there is no runner, or when every check still needed passed within a minute
in its last five passes here. A check that never passed is assumed heavy and
goes to the runner. `--local` and `--remote` override this.

## Agents

The agent of a run is taken from `CODEX_THREAD_ID`, `CLAUDECODE` or
`CITRUS_AGENT`, and shown in `status` and `stats`.

## Integration

`citrus integrate` merges `main` (fetching it first when it names a remote
branch). A check that passed on the sources before the merge stays proven
when the incoming paths do not select it. When any incoming path is claimed
by no group or check, nothing is carried over. `--push` lands the result
through the merge queue (below) and waits for it.

## Merge queue

`citrus queue add [--release <unit>[:minor|major]]` queues the committed
`HEAD` of a worktree for the base and returns: the owner does not wait. One
processor per clone (started by `queue add`, gone when the queue is empty)
merges the waiting branches together onto the tip of the base in its own
checkout (`<checkout>.citrus-queue/queue`, or `CITRUS_QUEUE_DIR`), runs the
checks that batch needs once (`citrus run --base <tip>`, in the pool when
one serves; proven checks are reused) and fast-forwards the base. A red batch
is halved until the branch that breaks it is found; the others land. A branch
that conflicts with the base is set aside as `conflict`.

Each entry is one row in the state and moves only through Citrus:
`queued → checking → merged → releasing → released`, or `failed`,
`conflict`, `cancelled`, `release_failed`. Asking again with the same commit
returns the same entry (`--retry` queues a failed one again); a newer commit
of the worktree replaces the one still waiting. `citrus status`,
`citrus tasks` and `citrus queue` show the queue; `citrus queue wait` waits
for this worktree's entry, `--release` also for its releases.

An entry marked `--release <unit>` starts `citrus release start <unit>
--approve` once merged, from the queue's checkout of that unit at the merged
commit (prepared by the project's `setup-worktree` task, when it has one).
One release per unit at a time: the next waits for the running one, and the
newest merged commit carries the ones before it. Gates, steps and verify are
the release's own.

A run whose check is already being checked by an earlier unfinished run with
the same fingerprint waits for that result (`joined`) instead of checking it
again. The agent stops a pool check as hung once it has run four times its
usual duration, twenty minutes past it and half again its longest pass of the
last 30 days (a cold cache), and never before 30 minutes; a check holding a
lane with a time limit is left to the lane until five minutes past it. Its
clock runs only while its own commands run: waiting for the checkout's turn
or for a lane (`citrus lane run`) does not count. A hung batch goes back to
the queue once per run; a second hung check fails. A stopped batch's local run
is cancelled with it, so its commands and the lanes they hold end too.


Use `ci::task(name)` to declare a task for `citrus do`. Checks and tasks can
mix `ci::command(handle, text)` and `ci::body(handle, path, seconds)` calls.
A body is a standalone hrust program. Services accept `start_body`,
`ready_body`, and `stop_body`. For a command inside a body whose inputs Citrus
can infer, declare it with `ci::inputs_command(handle, text)`. Use
`ci::paths_from(handle, adapter, selector)` for Cargo, Next.js, and package
closures. For plan tests, register `ci::plan_test(name, path)` and use
`ci::plan_of(paths)` and `ci::selects(plan, name)` in the test program.
For long-running programs use `ci::run_logged(argv, seconds)` to stream both
output streams to the check log. `ci::run_priority()` returns the priority Citrus
gave the run, or `"0"` when it is unset.
Use `ci::env_file(handle, path)` to load a checkout-relative environment file,
`ci::meta(handle, json)` for metadata, and `ci::covers(handle, names)` for checks
covered by this check. Use `ci::work_board("origin", origin)` to share a work
board, `ci::guide_command(section, command, description)` to list a command in
the guide, and `ci::label(name, condition_json)` to report matching plan labels.
A plan test can use `ci::plan_change(paths, profile, env)` to specify a profile
and a list of `KEY=value` overrides. Use `ci::owners(plan, path)` and
`ci::groups_of(plan, path)` for path assignments and `ci::plan_entries(plan,
field)` for checks, groups, labels, unclaimed paths or artifacts.
See [the hrust configuration design](design/hrust-config.md) for deployment
declarations and command output.

### Migrating a legacy configuration

Run `citrus migrate` to generate `citrus.hrs` alongside the existing
configuration. It exits with status 1 when it reports unsupported constructs,
with a file, line, and column for each. The generated configuration reports
an error until you complete those edits. Existing `citrus.hrs` files are
preserved.

Run `citrus migrate --check` to compare declarations, effective input
globs, cache eligibility, static argv, deployment settings and step order.
It also compares the plans for every legacy profile. By default the sample
contains the repository's files other than the legacy configuration and the
root `citrus.hrs`. Pass `--paths-file FILE` for a specific change set, one
path per line. The comparison reads both formats directly. It compares
signal command declarations without invoking them. Manually rewritten
dynamic bodies need behavioral tests. Configuration filenames and source
locations do not participate in the comparison.

For dynamic bodies, JSON output lists unmatched pairs in `unverified_bodies`.
After verifying equivalent behavior separately, put the verified pairs in a
JSON array and pass it with `migrate --check --body-evidence FILE`. Each entry
is tied to both implementation digests and the hrust time budget. Comparison
still checks the step's position, environment and arguments. Any unused entry
fails the comparison. The evidence file has no effect on ordinary plans,
execution or receipt reuse.
