# Artifact cache

Use a step for a deterministic check or a command producing a fresh directory.
Run it from the same relative directory in each checkout. For example, in Citrus

```sh
citrus cache step --input scripts/cas-actions.py --input scripts/test-cas-actions.py \
  --toolchain "$(python3 -V)" -- python3 -I scripts/test-cas-actions.py
```

For generation, add `--output generated` and name the generator, its configuration
and source directories with repeated `--input`. An npm project with a single
self-contained dependency tree can use

```sh
citrus cache step --input package.json --input pnpm-lock.yaml \
  --toolchain "$(node -v) $(pnpm -v)" --output node_modules \
  -- pnpm install --frozen-lockfile --ignore-scripts
```

Include any other relevant files such as .npmrc, workspace configuration,
patches and SDK pins. Use `--env NAME` for additional environment dependencies.
Use the normal pnpm store for workspaces with links outside node_modules.
Keep deployment, signing, network probes and other side effects outside steps.

## Identity and storage

A result key covers the command and flags, output name, declared inputs
(including modes and recursively sorted directory entries), caller-supplied
toolchain identity, common build flags, and lockfiles in the invocation directory.
Citrus detects Cargo.lock, pnpm-lock.yaml, package-lock.json, yarn.lock,
Package.resolved and MODULE.bazel.lock. The existing citrus-check-result/1
hash also includes OS, architecture, Citrus revision and build compiler.
The caller must cover dependencies read indirectly, including tools resolved
through PATH. The existing cross-machine pool receipt format stays unchanged.

An exclusive producer lock coalesces equal steps. A failed command or changed
inputs publish nothing. An exact match on a pre-existing directory can hit.
A differing directory belongs to the caller. Citrus runs the command there
without publishing a potentially mixed tree. A fresh restore checks each
digest in staging before installing the tree. Local cache errors or missing
objects allow the command to run. APFS clonefile shares blocks while preserving
independent permissions and writes. Non-Mac runners copy to isolate mutable
outputs.

The private host store lives under CITRUS_WORKTREE_CACHE (default
`~/.cache/citrus/worktrees`). Its cas entry contains results keyed by action
and blobs keyed only by SHA-256. A shared lease excludes GC while the store is
active. `citrus cache status` includes the managed cas category. Set
CITRUS_CACHE_CAS_GIB to override the 16 GiB category cap. The global GC
budget also applies. Cold files may disappear independently.

## Tool adapters

* `citrus cache run cargo -- cargo check --locked` leases a target shared by
  clones with the same origin URL. Cargo controls freshness. On macOS Citrus
  coalesces completed libraries, metadata, objects and build-script outputs.
  Incremental state remains private to the leased target. sccache is independent.
* `citrus cache run xcode --input Package.resolved -- xcodebuild -scheme App build`
  leases DerivedData and module caches by origin, Xcode version, SDK overrides,
  arguments and declared files. Xcode decides what to rebuild. Run under the
  normal Mac build lane. Do not supply a second derivedDataPath.
* The Swift driver and iOS action graph retain their native action keys and
  coalesce files at commit time, including code generation. Bazel itself keeps
  its native disk cache. Actions migrated to Citrus use the same host blobs.
* Explicit targets, pool images and existing pnpm stores retain their native
  behavior. A step can export a relocatable output directory. Never transport
  a live mutable target or DerivedData as proof of a successful check.

## Mac and GitHub Actions

`--export DIR` writes only the selected result and its reachable blobs to a
fresh directory. `--import DIR --manifest-sha256 HEX` requires a digest
obtained independently of the untrusted cache. A hash from the same untrusted
download provides no producer authentication. A miss runs the command locally.
No remote step writes a blanket PASS into the pool.

The Citrus CI workflow exercises the transport with the policy tests and a
deterministic 1 MiB output. It publishes only this public export on pushes to
main. The reader checks the repository, workflow path, push event, main branch,
successful conclusion, artifact digest and archive paths. Use the checked
Mac binary of that run and Python 3.14 on PATH. With RUN set to its Actions ID

```sh
pin=$(python3 scripts/cas-actions.py download "$RUN" /tmp/from-actions)
python3 scripts/bench-cas.py "$CITRUS" --remote /tmp/from-actions --pin "$pin"
```

To test the other direction, create the same export locally and explicitly
publish it to the public repository. This requires a GitHub writer. The
workflow dispatcher pins a SHA-256 separately from the Git blob address.
A dispatch cannot publish the trusted main artifact.

```sh
python3 scripts/bench-cas.py "$CITRUS" --export /tmp/from-mac
python3 scripts/cas-actions.py dispatch-public /tmp/from-mac
```

This GitHub adapter caps an export at 32 MiB. Keep private outputs on private
storage. The commands never synchronize an entire cache. The benchmark requires
a remote hit when requested, so a failed exchange is visible. Its payload
measurement counts distinct APFS clone IDs across identical unmodified outputs
and the stored blob. It excludes inputs, filesystem metadata, transfer time,
and unrelated build directories. Run benchmarks on Mac Home through the heavy lane.
