# Tracked work

Tracked work follows one piece of agent work from the card that asked for it
to a verified release, so a lead does not have to remember what is merged and
not released, or who went silent. It lives in the repository's state beside
the queue and releases (`work_tasks`, `work_links`, `work_events`). It is
separate from `citrus task <title>` / `citrus tasks`, which describe worktrees.

```sh
citrus work new "Weekly left counter" --id weekly-left --card Q-436 --unit garvis --about "…"
citrus work claim t-weekly-left --as lead2 --lease 2h   # from the worktree doing it
citrus work report t-weekly-left "migration ready, handler next"
citrus queue add --task t-weekly-left --release garvis  # Citrus takes it from here
citrus work show t-weekly-left
citrus work verify t-weekly-left "hub shows the counter" # when no verify step proved it
citrus work close t-weekly-left
citrus works                     # as stored; --all with closed ones
citrus works --turn lead2        # whose turn it is
citrus works --stuck --exit-code # what nobody moves (JSON for a watcher; 1 when any)
citrus work defer t-weekly-left --because apple "after the store review" --until 2027-01-15
citrus work wait t-weekly-left --after t-weekly-api
citrus works --deferred          # --waiting: what waits for what
```

A task is named `t-<slug>` (`--id`, else `t-<utc>-<random>`); commands take the
id, the id without `t-`, its card (`Q-436`) or a unique prefix. `work new`
again with the same id and title returns the same task. Every command changes
the task under a row lock; a closed task refuses claims, reports, links,
verification and queue entries.

## Step and turn

| Step | Set by |
|---|---|
| `open` | `work new` |
| `claimed` | `work claim` |
| `in-queue` | `queue add --task` (or `work link --queue`) |
| `merged` | its queue entry landed |
| `released` | every unit it must reach has a passed release carrying its merges |
| `verified` | those releases ran a `verify` or `postcheck` step (an `apply` ends with `verify`), or `work verify` (on a released task; `--force` before) |
| `closed` | `work close` |

`work show` and `works --stuck` bring a task up to date: Citrus moves it
forward (never back) on its queue entries, the releases they started and,
for a unit released later by hand, the first passed (or running) release of
the unit whose commit carries the task's merges. That write happens only if
nobody moved the task since it was read, so it never reopens a closed task.
A release's state is read as stored (`citrus release show` on its machine
settles a lost one). `works` alone shows what is stored.

The turn is always one of `owner`, `lead`, `lead2`, `agent`, `citrus`.
`work claim --as` makes it the claimant's (`lead`, `lead2`, else `agent`);
`work report` returns it to the lead, except that lead2's work stays
lead2's (`--turn` to another, `--done` releases the claim); the queue and releases make it `citrus`; merged without a release
in flight, released or verified it is the lead's, and the claim is released
once merged. When every queue entry of the task failed, conflicted or was
cancelled, the turn goes back to the claimant (else the lead). A later
`queue add` without `--task` follows the task only when it queues the same
branch as the task's last entry from that worktree, that entry did not land
and the task is not past `in-queue`; otherwise Citrus names the task and
`--task` links it.

The units a task must reach are those named by `--unit` and those its queue
entries release (`queue add --release`).

## Held work: deferred and waiting

```sh
citrus work defer t-android --because owner-answer "OD-337: iOS only for now" [--until 2027-03-01|11:00|9h]
citrus work undefer t-android
citrus work wait t-store-submit --after t-relay-build,t-picker-flicker
citrus work wait t-store-submit --clear
citrus works --deferred          # why, until when
citrus works --waiting           # for which tasks
```

A held task is open but out of the open work: `works` (and `--turn`) leave
it out, the budget does not propose it, `works --stuck` does not name it
(and `work show` shows no stuck lines for it). `works --all` lists it, and
`works --json` gives every task `hold` (`deferred`, `waiting` or null) and
`waiting_for` (the tasks it still waits for): a board draws its
«Отложено» and «Ждут» lists from them.

- **Deferred** (`work defer`): put off on purpose, past today only for a reason
  outside us (`--because apple|google|bank|platform-limit|owner-answer|client-answer|external`;
  our own queue or load is refused); `defer`
  again changes the reason or date. `--until` takes a date (midnight UTC),
  a time of day (`11:00`: the next one in this machine's zone), a date and
  time (`2026-12-09T11:00`, `Z` for UTC) or a duration from now (`9h`,
  `14d`), ahead of now.
- **Waiting** (`work wait --after`): until each named task is merged (or
  further) or closed. The tasks must exist and be neither merged nor
  closed, never the task itself; a wait that would close a cycle is refused
  with the cycle (`t-a → t-b → t-a`). Repeating `--after` adds tasks;
  `--clear` drops the wait.

A deferral whose `--until` passed, and a wait whose tasks are all done,
count as open at once. Citrus writes them back — the deferral or the wait
ends with an event by `citrus`, the turn becomes the claimant's (else the
lead's) — and tells the lead through the budget's `notify` command
([budget.md](budget.md)): «пора вернуться: <task> — <title> (отложено до
…: <reason>) → <who>», «можно начинать: <task> — <title> (дождалась …) →
<who>». `budget tick` does it every tick; `works`, `works --stuck` and
`work show` do it too where `notify` is configured, so a machine that cannot
tell the lead leaves it to one that can. Each task comes back once: the
write happens under its row lock only while it is still due.

## Several repositories, one board

A repository whose tasks live on another one's board (a fork kept beside a
monorepo) names it in its `citrus.ci`:

```
#![work_board(origin = "git@github.com:owner/monorepo.git")]
```

`origin` is the board repository's `remote.origin.url` exactly as its clones
have it (or `schema = "citrus_…"`). The `work` commands and `works` there read
and write the board's tasks; `queue add --task` and `work link --queue/--release`
link the entry or release with its schema (`q-…@citrus_…`) and the Git
directory it came from (a `repo` link). Reading the task from either
repository follows the entries and releases in their own schemas, so a merge
or release in the fork moves the board's task. A unit released later by hand
counts when its release carries the merge, asked in that Git directory — on
a machine without it, only the releases the queue started count.

## Stuck

`citrus works --stuck` names, for open work:

| Kind | When | To |
|---|---|---|
| `silent` | claimed, the turn is the claimant's, no event, commit on its branches or run in its worktrees within the lease (default 2 h) | lead |
| `queue_failed` | every queue entry failed, conflicted or was cancelled | the turn's holder |
| `release_failed` | a linked release ended without passing and none passed since | the turn's holder |
| `unreleased` | merged more than `--unreleased-after` (15 m) ago, a unit not released, nothing releasing | the turn's holder |
| `unverified` | released more than `--unverified-after` (2 h) ago: the unit has no verify or postcheck step | the turn's holder |
| `idle` | no event, commit or run for `--idle-after` (24 h), and the turn is outside the owner | lead |

Held work (deferred or waiting) is never stuck.

The turn's holder is the lead while the turn is Citrus's. `--stuck` only
reports; delivering the lines (a watcher every few minutes) is the project's.

## Budget queue

`work new --approve --priority … --kind … --estimate …` and `work plan <task>`
(`--approve`, `--unapprove`, `--priority`, `--kind`, `--estimate <percent>|auto`,
`--pack <name>|any`) place a task in the queue `citrus budget` starts work from
under usage limits ([budget.md](budget.md)). `works` shows them in brackets.

## GitHub PR queue

On the machine running the queue, authenticate `gh` with access to merge PRs
and write commit statuses on the repository. From a clone whose `origin` is
that GitHub repository, run:

```sh
citrus queue add --pr 123 --wait
citrus queue
```

The queue takes an open, ready PR between branches of the same repository,
and records its head and target branch. Waiting PRs of one target, eight at
most, are merged together on its tip and checked once; then each lands with
GitHub's merge-commit method, and the target ends at the checked tree. A red
batch is halved until the PR that breaks it is found; the others land. A
batch is halved at its first red check and the rest of its run is cancelled, unless somebody's
own run waits for one of those checks; a PR alone is
checked to the end, so its status names everything that is red. `--solo`
checks an urgent PR by itself, next; give it again for a PR that already waits. Queue and check statuses appear separately
on the PR head. Use one queue host for the pilot.
To retry a failed entry, run `citrus queue add --pr 123 --retry`.

The GitHub merge API guards the head SHA. Citrus rechecks a moving base and
compares the landed tree and first parent to what it tested. A base update
that races the merge API can still land and is reported as requiring
verification. Use GitHub branch rules when the repository plan supports them
to require PRs and prevent other actors from bypassing the queue.
