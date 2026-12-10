# Citrus configuration in hrust

Citrus will load project configuration from `citrus.hrs`. Checks, groups, profiles, services, tasks, artifacts, and releases are declared with ordinary hrust functions and calls to the Citrus host API. Both configuration formats compile to the same Citrus project model during migration.

## First supported format

This is the `tests/fixtures/hrust/make.ci` example expressed with the proposed API. The command macro registers a command descriptor during Load.

```rust
macro_rules! run {
    ($check:expr, $command:literal) => {
        ci::command($check, $command)
    };
}

fn main() -> Result<(), String> {
    let api = ci::check("test_api")?;
    ci::describe(api, "API unit tests.")?;
    ci::paths(api, vec!["api/**".to_string()])?;
    ci::reads(api, vec!["Cargo.lock".to_string()])?;
    run!(api, "make test-api")?;

    let docs = ci::check("lint_docs")?;
    ci::describe(docs, "Markdown links and spelling.")?;
    ci::paths(docs, vec!["docs/**".to_string(), "*.md".to_string()])?;
    run!(docs, "make lint-docs")?;

    Ok(())
}
```

`ci::group("name")?` creates a group handle. `ci::in_group(check, group)?` attaches a check. `ci::paths`, `ci::reads`, and `ci::cache` work on either handle and preserve the existing inheritance and override rules. The first implementation can use validated integer handles and the pinned `Engine::register_fn` API. A group fixture will exercise `ci::when_touched(check, globs)?` and inherited paths.

## Load, Plan, Run, and Test

- **Load.** Citrus compiles and runs `main` with a bounded `Engine` whose host functions only register declarations. Host calls append typed records to a temporary registry. Citrus validates and commits the registry only after a successful run. `mod` sources come from the same checkout or Git revision as the entry point. Late-bound facts such as changed paths, signals, and active profile are unavailable in Load.
- **Plan.** Both frontends produce the same `Project`, `Check`, `Cond`, and `Step` model. `ci::when_touched` records a `Cond` for the planner to evaluate. With explicit paths, both the path match and the condition are required. A condition-only check retains its current selection semantics. The full API will add named path sets, condition composition, and the remaining predicates.
- **Inputs and cache.** `paths` selects checks and contributes to their inputs. `reads` adds fingerprint inputs without claiming paths. `cache(handle, bool)` is an explicit override and an omitted call inherits the existing default. Track the loaded `.hrs` module graph as configuration inputs and preserve command-derived inputs. For converted configurations, compare the effective inputs and cache eligibility as well as selected checks.
- **Run.** For a static `run!`, Citrus reuses its command parser and tool adapters, then produces the same native process step and argv. Shell use stays explicit. Later, `run!` and `cmd!` inside hrust bodies preserve interpolation, splat, environment overrides, output, and error semantics. Load-time command descriptors give the planner the information it needs for literal commands. Dynamic commands require explicit inputs when they cannot be inferred. Task, service, and release bodies run in the Run phase with their own host context.
- **Test.** A `.hrs` config registers plan tests by name. `citrus test [filter]` selects those functions and invokes them with a Plan-only host API, including `ci::plan_of(paths)` and `ci::selects(plan, name)`. Existing `.ci` `#[test]` functions keep their current behavior. A future discovery API can support `#[test]` in `.hrs` if the language exposes it generically.

## Rollout

| PR | Scope and acceptance |
|---|---|
| 1 | This design. |
| 2 | Load root `citrus.hrs` for checks, groups, touched conditions, and static `run!`. Add `src/lang/hrust_config.rs`, route discovery through `src/model.rs`, and reuse check and command lowering from `src/lang/{compile,parser,tools}.rs`. Compare the public Make example in both formats in `tests/cli.rs`. Add grouped, touched-only, unchanged, and invalid-config cases. Compare names, selection reasons, inputs, and argv. Exercise the working tree and revision loads. |
| 3 | Add the remaining planner predicates, cache settings, project options, modular config and plan tests. Compare cache behavior and test selection for both formats. |
| 4 | Add profiles, services, and tasks, including executable hrust bodies and command output. Exercise lifecycle, inherited environment, and failure handling. |
| 5 | Add artifacts, environments, and releases. Compare artifact keys, deployment plans, step order, and rollback on public fixtures. |
| 6 | Add `citrus migrate`. Generate `.hrs` alongside `.ci`, report unsupported constructs with locations, and offer a parity check before switching. Convert the bundled examples and Citrus itself after parity. Remove the `.ci` loader in a separate PR at the end of the compatibility window. |

During the transition, `.ci` wins when both formats exist. A later explicit format selector enables side-by-side trials, including revision loads and pool execution. `citrus.hrs` is selected automatically when it is the only configuration. Each load uses a single format, and an error in the selected file is reported directly.

PRs use GitHub Actions on Linux and macOS. Run `cargo test --locked` and `.ci` and `.hrs` plan tests. Use public fixtures for migration and compatibility coverage.

## Changes in hrust

The first loader needs no upstream change. The pinned engine already supports scalar values, lists of strings, registered host functions, and `macro_rules!`.

Propose upstream changes separately when later stages need them. Candidates are typed invocation of a named function in a compiled script, source spans for host calls and macro invocations, and structured values at the host boundary. Generic embedding improvements belong in hrust. The `ci` module, command semantics, planner, migration code, and fixtures belong in Citrus.

## Tasks and Run-phase bodies

`ci::task(name)?` registers a task listed and executed by `citrus do`.
Checks and tasks accept ordered `ci::command(handle, text)?` and
`ci::body(handle, "path/to/body.hrs", seconds)?` calls. Services accept
`start_body`, `ready_body`, and `stop_body` alongside static phase commands.
Each body is a standalone hrust program with a `main` function. Body and
module sources are resolved from the selected checkout or Git revision.
Give checks explicit paths and reads for inputs used by dynamic bodies.

Within a body, `ci::run(argv, seconds)` yields stdout or an error on nonzero
exit. `ci::exec(argv, seconds)` and `ci::exec_env(argv, overrides, seconds)`
yield `[code, stdout, stderr]`. Overrides are a list of `KEY=value` strings.
Construct argv with hrust strings and lists, including `format!` and
`Vec::extend` for interpolation and splats. `ci::var` reads the step's
effective environment.

## Delivery declarations

`ci::artifact(name, json)?` and `ci::environment(name, json)?` accept JSON
objects with the fields of the Citrus artifact and environment models.
Use `"null"` for a lock-only environment. Artifact keys use the same
declaration and Git input identities in both formats.

`ci::release(name, environment, description, checks)?` returns a release
handle. Use `ci::version(release, initial, scope)?` to configure versions.
`ci::step(release, name, production)?` declares a step in execution order.
Use `step_command` or `step_body` with that step handle to add work.
`recover_command` and `recover_body` add recovery work to a step.
`rollback_command` and `rollback_body` take the release handle.
Body calls take a script path and a timeout in seconds. In release bodies,
`ci::arg` exposes `version`, `previous`, `commit`, and `unit`.

Use `ci::rollback_production(release, true)` to require approval for rollback.
Add rollback recovery actions with `rollback_recover_command` or
`rollback_recover_body`.

Runtime `run!` and `cmd!` aliases can wrap the argv API in a body. This keeps
interpolated strings as single arguments and lets the body inspect failures.

```rust
macro_rules! run {
    ($argv:expr, $seconds:expr) => { ci::run($argv, $seconds) };
}
macro_rules! cmd {
    ($argv:expr, $env:expr, $seconds:expr) => { ci::exec_env($argv, $env, $seconds) };
}

fn main() -> Result<(), String> {
    let name = "example";
    let args = vec!["printf".to_string(), "%s".to_string(), format!("<{name}>")];
    let output = run!(args.clone(), 10)?;
    let result = cmd!(args, vec!["MODE=demo".to_string()], 10)?;
    assert_eq!(output, result[1]);
    Ok(())
}
```
