# Budget: admission control under usage limits

`citrus budget` decides when approved work may start on agents whose use is
capped by weekly limits ("packs", e.g. two accounts that reset on different
days). It is admission control, not a straight-line pace: every tick it
forecasts what each pack will have left at its reset and only starts work
that fits before that reset.

```sh
citrus work new "Feed switch" --id feed-switch --approve --priority owner --kind ios-build
citrus work plan t-polish --approve --priority later --kind text --estimate 3
citrus budget                      # packs, forecasts, the queue, what it would propose
citrus budget tick                 # every 15 min: record, decide, send new proposals
citrus budget tick --dry-run       # the same, nothing recorded or sent
citrus budget accept bp-1a2b --as lead2
citrus budget edit bp-1a2b --pack b --estimate 6     # change, then accept
citrus budget edit bp-1a2b --reject "after the release"
citrus budget record r-42 --task feed-switch --pack a --kind ios-build --pid 4242
citrus budget record r-42 --result run.json --exit 0  # the agent's JSON result: its cost
```

## The queue

The queue is `citrus work` tasks that are approved (`--approve`), open and not
yet in the merge queue (step `open` or `claimed`, after the task is brought up
to what its links prove: a task merged or released meanwhile has left it).
Not in it either:

- a task its claimant reported done (`work report --done`) with nothing since
  but the budget's own answers: the lead closes it or claims it again;
- a task with an agent of its own, running or stopped (SIGSTOP by hand): no
  second agent is proposed, whoever stopped it resumes it. Only a task the
  budget paused (`paused`) comes back, as **resume**;
- held work: a task deferred (`work defer`) or waiting for other tasks
  (`work wait --after`) until it comes back ([tasks.md](tasks.md#held-work-deferred-and-waiting)).

Work set aside for a while (an area on hold by an owner decision) is
deferred (`work defer`), keeping its approval for when it comes back. Each
`budget tick` also brings held work whose time came back and tells the
lead through `notify`. Each task has:

| Field | Set by | Meaning |
|---|---|---|
| approved | `work new --approve`, `work plan --approve/--unapprove` | the lead agreed to do it |
| priority | `--priority owner\|prod\|plan\|later` | owner > prod (incidents, bugs) > plan > later; empty is plan |
| kind | `--kind ios-build\|server\|text\|…` | prices it from history and counts it against machine limits |
| estimate | `--estimate <percent>` (`work plan --estimate auto` clears it) | its cost in percent of a pack; otherwise the median of finished tasks of its kind, otherwise `default_estimate` |
| pack | `work plan --pack <name>\|any`, `budget accept/edit` | the pack it runs on |
| paused | a `pause` proposal carried out | its agent is stopped (SIGSTOP), not killed |

There are no deadlines: the resets are the deadlines.

## A tick

For each pack:

1. **left** — the pack's `usage` command prints `{"left": <percent>, "reset": <unix seconds>}`;
   without `reset` the configured weekly reset (`weekday`, `time`, `zone`, with
   daylight-saving time) is used.
2. **running** — agents found in the process list (`agent.program` with
   `agent.arg`, e.g. `claude -p`); the pack from their environment (`env`
   values, `env_present`, `env_absent`; only those variables are read, no other
   value is kept), the task from the run recorded with their pid. Each costs its
   estimate less the share its time already spent, never under a fifth.
3. **background** — use outside the queue (support, the lead) by local hour of
   day: the mean of quiet 15-minute windows (no agent of the pack running) of the
   last `history_days`, an hour with fewer than two samples takes the overall
   mean, no history takes `background_per_hour`. Summed hour by hour to the reset.
4. **forecast** = left − running − background; **spare** = forecast − reserve.
5. **decision** — `take` when forecast > reserve + `margin`, `stop` when
   forecast < reserve, else `hold`. A new decision is taken only after the
   numbers said it in every tick for `hysteresis` (30 min).

Then the proposals:

- a `stop` pack proposes to **pause** its lowest-priority running task;
- `take` packs get **take** (or **resume**, for a paused task) proposals, in this
  order: by priority, begun work (claimed, or paused) first within its
  priority, then by age — nothing new of a begun task's priority or lower is
  proposed while it waits, but more urgent new work does not wait behind it
  (a paused `later` task never holds back an `owner` one); `later` only with
  `later_margin` spare;
- a task goes where it fits: estimate ≤ the pack's spare (each proposal uses
  it up), its typical hours ≤ the hours to the reset, its pinned pack if any,
  and within every machine limit (`limits`: at most `max` running tasks of
  these kinds);
- only agents that run take capacity: a stopped agent (SIGSTOP, by the budget
  or by hand; `ps` state `T`, Linux `t` too) holds no machine slot and is not
  counted in its pack's agents or running cost. Its task still has its agent,
  so it is not proposed again (above); continued, the agent counts again;
- small tasks go to the pack that resets first (what is left there is lost),
  large ones (estimate ≥ `large`) to the pack that resets last; no large task
  in the last `endgame` hours before a reset, so the end of a pack is used up
  with short work;
- at most `max_proposals` per tick.

A new proposal is stored with an id (`bp-1a2b`) and sent to `notify` (stdin)
with the numbers; one still open is not sent again. The lead answers:

- `budget accept <id> --as lead|lead2` — the task's turn becomes the lead's,
  its pack is set; a pause stops the task's recorded agents and marks it paused,
  a resume continues them;
- `budget edit <id> [--pack] [--estimate] [--priority] [--kind]` — the change
  stays on the task (the next tick estimates with it), then the proposal is
  accepted; `--reject` declines it, and the task is not proposed again for
  `reject_quiet`.

An accepted task is not proposed again while its agent starts (`repeat`);
proposals nobody answers expire after a day. A tick withdraws an open proposal
that no longer holds (its task closed, reported done, out of the queue or with
its agent; a pause whose agent is not running), and `budget` shows only those
that hold. `--reject` never fails on a proposal already withdrawn or expired,
nor on one whose task is closed (the closed task is left as it is). With `auto` (configuration, or
`tick --auto`) a tick carries out pauses and resumes itself; starting agents
stays with the lead.

## History

`budget_ticks` keeps each pack's reading, forecast and decisions;
`budget_runs` each agent run (`budget record`: its start with task, pack, kind
and pid; its end with the cost from `claude -p --output-format json` or
`stream-json`). The percent of a pack one USD of agent cost uses is learned
from windows where agents ran (their use beyond the background over their
cost); until there is a dollar of history, `pct_per_usd` is used. A run whose
agent is gone without an end is closed at the next tick with its cost unknown.

## Configuration

`--config`, else `CITRUS_BUDGET`, else `~/.config/citrus/budget.json`:

```json
{
  "packs": [
    {"name": "b", "title": "second", "reserve": 3,
     "usage": ["/path/usage.sh", "b"],
     "reset": {"weekday": "sun", "time": "07:00", "zone": "Europe/Madrid"},
     "env": {"CLAUDE_CONFIG_DIR": "~/.claude-b"}},
    {"name": "a", "title": "main", "reserve": 1,
     "usage": ["/path/usage.sh", "a"],
     "reset": {"weekday": "tue", "time": "17:00", "zone": "Europe/Madrid"}}
  ],
  "limits": [{"name": "mac-heavy", "kinds": ["ios-build", "android-build"], "max": 3},
             {"name": "build-slots", "kinds": ["server"], "max": 2}],
  "notify": ["/path/alert", "--source", "citrus-budget"],
  "auto": false
}
```

Other keys and defaults: `margin` 3, `large` 8, `later_margin` 6,
`hysteresis` "30m", `endgame` "2h", `repeat` "2h", `reject_quiet` "6h",
`default_estimate` 5, `default_hours` 1.5, `pct_per_usd` 0.1,
`max_proposals` 3, `history_days` 14, `agent` `{"program": "claude", "arg": "-p"}`;
per pack `background_per_hour` 0.3, `env_present`, `env_absent`. A zone is
`UTC`, a zoneinfo name (its file's POSIX rule) or a POSIX TZ rule
(`CET-1CEST,M3.5.0,M10.5.0/3`). Credentials stay inside the usage command:
Citrus never sees them.
