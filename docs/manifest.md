# Checks, fingerprints and receipts

How checks are declared is in [configuration.md](configuration.md). This
page is the contract other tools rely on: paths, the `CITRUS_CHECKS` file,
the input fingerprint and receipts.

## Paths

- Check names: `[a-z0-9][a-z0-9._-]*`; a check in a group is `group.name`.
- Globs are repository-relative: `*` and `?` stay inside one path segment,
  `**` matches anything, `**/` matches zero or more whole directories.
  `dir/**` also matches `dir` itself (a gitlink, or a directory removed in a
  diff).
  Absolute paths and `..` are rejected; a glob matching no file is reported.
- `!glob` excludes: in each of `paths` and `reads`, the last glob that
  matches a path decides, as in `.gitignore`
  (`["crates/backend/**", "!crates/backend/src/bots/clyer/**"]`). Tools
  computing the fingerprint apply the same rule when they select files.
- A pass is reused while `paths` + `reads` are unchanged, so they must list
  **everything** the check reads; `crate("pkg")`, `next("@app")` and
  `package("@lib")` derive that from the workspace. A check that depends on
  the outside world says `cache = false`.
- Editing a check's declaration selects it on the next plan.

## For the project's own tools: `CITRUS_CHECKS`

The runner runs with `CITRUS_CHECKS` set to a JSON file; `citrus targets --json` prints the same fields:

```json
{"toolchain": ["rust-toolchain.toml"], "files": ["citrus.ci"],
 "checks": [{"target": "api.unit", "description": "API unit tests", "cache": true,
             "inputs": ["api/**"], "extra_inputs": ["Cargo.lock"], "resources": ["database"],
             "meta": {"linux": true}, "source": ".citrus/api.ci:3",
             "declaration": {"env": {"SQLX_OFFLINE": "true"}, "extra_inputs": ["Cargo.lock"],
                             "inputs": ["api/**"], "run": [["run", "make", "test-api"]],
                             "target": "api.unit"}}]}
```

`inputs` are `#[paths]` and what its commands read (docs/design/language.md#commands),
`extra_inputs` are `#[reads]` and what its `make` targets read (their
Makefiles and the files their recipes name), `resources` are the services
in `#[needs]`.
`run` is what the check runs: a body that runs one fixed command line is
that process (`["run", program, args…]`); any other body is
`["script", "check:<name>", <digest of its source and the functions it may call>]`.

## Input fingerprint

The input fingerprint is SHA-256 over:

1. its `declaration` as JSON text with keys sorted, `", "` and `": "`
   separators and non-ASCII escaped as `\uXXXX` (Python's
   `json.dumps(declaration, sort_keys=True)`). `run` lists each step as
   `[kind, arguments…]`: `["run", program, args…]` for commands,
   `["wait.tcp", address, seconds]`, `["wait.http", url, seconds]`,
   `["wait.file", path, seconds]`, `["copy", from, to]`;
2. for each repository file matching any glob (tracked and untracked
   non-ignored files, sorted by path), then for each `toolchain` entry in
   order:
   - `missing:<path>\0` if the file does not exist, otherwise
   - `<path>\0x\0` or `<path>\0-\0` (executable for the current user or not)
     followed by the 32-byte SHA-256 of the file content.

The input fingerprint is then wrapped in the versioned result key
`citrus-check-result/1`, another SHA-256 over length-prefixed fields:

1. the input fingerprint;
2. the host operating system and architecture;
3. the exact Citrus source commit;
4. the Rust compiler release, commit, host and LLVM version used to build
   Citrus.

The resulting lowercase hex digest is the receipt fingerprint. This keeps
keys portable across checkouts with identical inputs and compatible execution
environments, while changing the key when inputs or the recorded environment
change. A remote cache consumer must still enforce which workflows may publish
trusted PASS results.

## Receipts

A PASS of a check is a file `<receipts>/<target>-<fingerprint>.pass`:

```
target=<name>
fingerprint=<hex>
result=PASS
completed_epoch=<unix seconds>
```

A receipt counts only if it is a regular file (not a symlink), owned by the
current user, not group- or world-writable, and younger than seven days. The
reader also validates that the body has exactly one each of `target`,
`fingerprint`, `result`, and `completed_epoch`; that the first two match the
file's requested target and fingerprint; that `result` is exactly `PASS`; and
that `completed_epoch` is a recent, non-future Unix timestamp. Malformed,
duplicate, mismatched, expired, or future-dated receipts are ignored.

These checks validate receipt integrity and freshness, not the identity of a
remote publisher. A service sharing receipts between Mac and GitHub Actions
must authenticate publishers and admit only trusted workflows (for example,
protected `main` builds); file ownership and a passing run alone do not
establish that trust. Untrusted pull-request jobs must not be able to publish
receipts consumed by protected builds.
