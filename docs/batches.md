# Build batches

`citrus batch run <kind>` asks for an expensive build (a simulator build, a
device gate, an Android build) of the worktree's commit. Requests of one kind
from different branches of one repository wait in a spool under
`~/.local/state/citrus/batches/<repository>/<kind>` and are built together:

1. One waiter of the kind leads (a `flock`). It enters the kind's lane at once
   when the lane is busy (waiting there costs nothing), otherwise after the
   kind's `window` (seconds; neighbours gather) or when `max` distinct trees wait.
2. When the lane is its own it claims the waiting requests: an `--alone`
   request (a release build) by itself, otherwise up to `max` distinct trees.
   Requests with the same tree ride along.
3. The branches are merged onto `base` (default `origin/main`, fetched) in the
   kind's kept worktree (`<spool>/tree`; what a build prepares there, like
   exported submodules, stays between batches) and `command` runs once there
   with `CITRUS_BATCH_OUT` (artifacts), `CITRUS_BATCH_ID`,
   `CITRUS_BATCH_BRANCHES`, `CITRUS_BATCH_COMMIT`.
4. Green: every member gets the result and the artifacts. A branch that does
   not merge with the others builds alone at its own commit. A red batch is
   split in halves until the breaking branch is alone. A group of one builds
   the requester's own commit, unmerged — the same as an unbatched build.
5. A request for a tree that is being built joins that build; one whose commit
   or tree already passed reuses the result.

```hrs
ci::batch("{\"name\":\"ios-sim\",\"lane\":\"mac-xcode\",\"window\":300,\"max\":6,
  \"command\":[\"/bin/sh\",\"-c\",\"sh telenok-scripts/citrus/setup-worktree.sh && python3 telenok-scripts/citrus/sim-check.py --out \\\"$CITRUS_BATCH_OUT\\\"\"]}")?;
```

`citrus batch status` (and `citrus pool`) shows what waits, what builds and the
last results; `citrus wait b-…` waits for a request; `--detach` queues and
returns. Logs and artifacts are kept 3 days.

The decision (join a running build, wait, start a batch of which requests) is
the pure function `combine::rule::decide`, without IO or clock; the scheduler
kernel takes it over as its `combine` rule.
