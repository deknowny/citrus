//! The pool (docs/design/runners.md): every machine that runs `citrus agent`
//! takes checks from a queue in a shared Postgres database. A run records its
//! working tree as a commit, pushes it to `refs/citrus/runs/<run>` of the
//! repository's own remote, queues one row per check, and follows the lines
//! the agents' executors print (the runner protocol).

use anyhow::{Context as _, Result, bail};
use postgres::Client;
use postgres::fallible_iterator::FallibleIterator;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

/// This build: a run asks agents for an executor of exactly this commit.
pub const VERSION: &str = env!("CITRUS_COMMIT");
const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");
/// An agent silent this long has stopped; its checks go back to the queue.
pub(crate) const STALE_SECONDS: i64 = 60;
const HEARTBEAT: Duration = Duration::from_secs(10);

/// Set by SIGTERM/SIGINT: the agent hands its checks back and leaves.
static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_stop(_signal: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

/// The batch was stopped with the agent; its checks go back to the queue.
#[derive(Debug)]
struct Stopped;

impl std::fmt::Display for Stopped {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the agent is stopping")
    }
}

impl std::error::Error for Stopped {}

/// The agent stopped the batch: `checks` ran far past their usual time.
#[derive(Debug)]
struct Hung {
    checks: Vec<String>,
    /// What the run's log says about each.
    lines: Vec<String>,
}

impl std::fmt::Display for Hung {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} hung", self.checks.join(", "))
    }
}

impl std::error::Error for Hung {}

/// The pool this person uses: `CITRUS_POOL`, else the first line of
/// `~/.config/citrus/pool`. Per person, not per repository.
pub fn url() -> Option<String> {
    if let Ok(value) = std::env::var("CITRUS_POOL") {
        let value = value.trim().to_owned();
        return (!value.is_empty()).then_some(value);
    }
    let text = std::fs::read_to_string(home().join(".config/citrus/pool")).ok()?;
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
}

/// An agent as admission sees it: labels, container labels, declined check patterns.
type AgentLabels = (Vec<String>, Vec<String>, Vec<String>);

#[derive(Default)]
pub struct Admission {
    pub accepting: Vec<AgentLabels>,
    pub draining: Vec<AgentLabels>,
}

/// A busy agent still accepts new work into the queue. A draining one only finishes
/// the jobs it has already claimed.
pub fn admission() -> Result<Admission> {
    let mut client = connect(&url().context("no pool configured")?)?;
    let mut admission = Admission::default();
    for agent in release_agents(&mut client)? {
        let labels = (agent.labels, agent.container, agent.decline);
        match agent.state.as_str() {
            "ready" => admission.accepting.push(labels),
            "draining" => admission.draining.push(labels),
            _ => {}
        }
    }
    Ok(admission)
}

/// Why nobody takes checks now: every agent that answers was drained on purpose. An
/// unreachable pool, or one whose agents are only gone, is not closed: other rules
/// decide there. Asked every few seconds by the queue, so the answer is kept a while.
pub fn closed() -> Option<String> {
    static LAST: Mutex<Option<(Instant, Option<String>)>> = Mutex::new(None);
    let mut last = LAST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((at, answer)) = last.as_ref()
        && at.elapsed() < Duration::from_secs(10)
    {
        return answer.clone();
    }
    let answer = url()
        .and_then(|url| connect(&url).ok())
        .and_then(|mut client| release_agents(&mut client).ok())
        .and_then(|agents| closed_by(&agents));
    *last = Some((Instant::now(), answer.clone()));
    answer
}

fn closed_by(agents: &[ReleaseAgent]) -> Option<String> {
    let drained: Vec<&str> = agents
        .iter()
        .filter(|agent| agent.state == "draining")
        .map(|agent| agent.name.as_str())
        .collect();
    (!drained.is_empty() && !agents.iter().any(|agent| agent.state == "ready")).then(|| {
        format!(
            "the pool is closed, `citrus pool resume {}` opens it",
            drained.join("` or `citrus pool resume ")
        )
    })
}

/// Why this machine takes no checks now: its own agent was drained on purpose. A check started
/// here undoes that (30.12: two named checks took the cores from a call the machine was kept
/// quiet for). An agent that stopped answering closes nothing.
pub fn closed_here() -> Option<String> {
    let mut client = connect(&url()?).ok()?;
    let row = client
        .query_opt(
            "select name, extract(epoch from drain_until)::float8, drain_reason,
                    extract(epoch from now())::float8
             from citrus.agents
             where state = 'draining' and seen > now() - interval '90 seconds'
               and resources->>'host' = $1
             order by name limit 1",
            &[&crate::lanes::host()],
        )
        .ok()??;
    let (name, now): (String, f64) = (row.get(0), row.get(3));
    let why = Drain::new(row.get(1), row.get(2), now)
        .note(&name, now)
        .unwrap_or_else(|| format!("`citrus pool resume {name}` opens it"));
    Some(format!("this machine is closed for checks ({why})"))
}

/// What `drain` leaves behind: the checks the agent still finishes and how many wait.
pub fn left_by(name: &str) -> Result<(Vec<String>, i64)> {
    let mut client = connect(&url().context("no pool configured")?)?;
    let running = client
        .query(
            "select check_name || ' (' || run || ')' from citrus.jobs
             where agent = $1 and state = 'claimed' order by claimed",
            &[&name],
        )?
        .iter()
        .map(|row| row.get(0))
        .collect();
    let waiting = client
        .query_one(
            "select count(*) from citrus.jobs j join citrus.runs r on r.id = j.run
             where j.state = 'queued' and r.state = 'open'",
            &[],
        )?
        .get(0);
    Ok((running, waiting))
}

#[derive(Debug)]
pub(crate) struct ReleaseAgent {
    pub name: String,
    pub state: String,
    pub host: String,
    pub labels: Vec<String>,
    pub container: Vec<String>,
    pub decline: Vec<String>,
}

pub(crate) fn release_agents(client: &mut Client) -> Result<Vec<ReleaseAgent>> {
    Ok(client.query(
        "select name, case when seen <= now() - interval '90 seconds' then 'gone' else state end,
                coalesce(resources->>'host', ''), labels, container, decline
         from citrus.agents order by name",
        &[],
    )?.into_iter().map(|row| ReleaseAgent {
        name: row.get(0),
        state: row.get(1),
        host: row.get(2),
        labels: row.get(3),
        container: row.get(4),
        decline: row.get(5),
    }).collect())
}

/// Whether an agent offering `labels` natively or `container` in an image can take a check that
/// needs `needs` (`requirements`), as `claim` matches them.
pub fn agent_fits(needs: &[String], labels: &[String], container: &[String]) -> bool {
    let within = |offered: &[String]| needs.iter().all(|need| offered.contains(need));
    within(labels) || (!container.is_empty() && within(container))
}

/// A recent, idle native slot can run this check without an image.
pub fn has_free_native_slot(needs: &[String]) -> bool {
    let Some(url) = url() else { return false };
    let Ok(mut client) = connect(&url) else {
        return false;
    };
    client
        .query_one(
            "select exists (select 1 from citrus.agents
             where state = 'ready' and seen > now() - make_interval(secs => 60)
             and running < slots and labels @> $1::text[])",
            &[&needs],
        )
        .is_ok_and(|row| row.get::<_, bool>(0))
}

pub fn native_check_tool(command: &[String]) -> Option<&'static str> {
    match command {
        [tool, sub, ..] if tool == "cargo" && matches!(sub.as_str(), "test" | "clippy") => {
            Some("rust")
        }
        [tool, sub, ..] if tool == "node" && sub == "--test" => Some("node"),
        [tool, sub, ..] if tool == "pnpm" && sub == "test" => Some("pnpm"),
        [tool, sub, script, ..]
            if tool == "pnpm"
                && sub == "run"
                && matches!(
                    script.split(':').next(),
                    Some("test" | "lint" | "check" | "typecheck" | "build")
                ) =>
        {
            Some("pnpm")
        }
        _ => None,
    }
}

/// The checks (name, requirements) no agent in `agents` can take: a pool run of them would wait
/// for an agent that is not there (a `macos` check of a fork while the pool has only Linux).
pub fn unservable<'a>(checks: &'a [(String, Vec<String>)], agents: &[AgentLabels]) -> Vec<&'a str> {
    checks
        .iter()
        .filter(|(name, needs)| {
            !agents.iter().any(|(labels, container, decline)| {
                agent_fits(needs, labels, container)
                    && !decline.iter().any(|pattern| like_match(pattern, name))
            })
        })
        .map(|(name, _)| name.as_str())
        .collect()
}

/// SQL `LIKE` (`%`, `_`, `\` before a literal one), as the claim query applies `--decline`.
pub fn like_match(pattern: &str, text: &str) -> bool {
    let (p, t): (Vec<char>, Vec<char>) = (pattern.chars().collect(), text.chars().collect());
    let (mut i, mut j, mut star, mut mark) = (0, 0, None, 0);
    while j < t.len() {
        if i + 1 < p.len() && p[i] == '\\' && p[i + 1] == t[j] {
            i += 2;
            j += 1;
        } else if i < p.len() && p[i] != '\\' && (p[i] == '_' || p[i] == t[j]) {
            i += 1;
            j += 1;
        } else if i < p.len() && p[i] == '%' {
            star = Some(i);
            mark = j;
            i += 1;
        } else if let Some(at) = star {
            i = at + 1;
            mark += 1;
            j = mark;
        } else {
            return false;
        }
    }
    p[i..].iter().all(|c| *c == '%')
}

/// Checks of open runs at `min_priority` or above still waiting for a slot; 0 without a pool.
pub fn waiting(min_priority: i32) -> Result<i64> {
    let Some(url) = url() else {
        return Ok(0);
    };
    let mut client = connect(&url)?;
    Ok(client
        .query_one(
            "select count(*) from citrus.jobs j join citrus.runs r on r.id = j.run
             where j.state = 'queued' and r.state = 'open' and r.priority >= $1",
            &[&min_priority],
        )?
        .get(0))
}

/// Whether the pool has run `id` (its checks are queued or done); true without a pool.
pub fn run_known(id: &str) -> Result<bool> {
    let Some(url) = url() else {
        return Ok(true);
    };
    let mut client = connect(&url)?;
    Ok(client
        .query_opt("select 1 from citrus.runs where id = $1", &[&id])?
        .is_some())
}

/// `postgres://user:secret@host/db` without the secret, for messages.
pub fn redact(url: &str) -> String {
    match (url.find("://"), url.rfind('@')) {
        (Some(scheme), Some(at)) if at > scheme => {
            let credentials = &url[scheme + 3..at];
            match credentials.split_once(':') {
                Some((user, _)) => format!("{}{user}:***{}", &url[..scheme + 3], &url[at..]),
                None => url.to_owned(),
            }
        }
        _ => url.to_owned(),
    }
}

pub fn connect(url: &str) -> Result<Client> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // A pool behind its own certificate authority.
    if let Some(ca) = std::env::var_os("CITRUS_POOL_CA").filter(|value| !value.is_empty()) {
        use rustls::pki_types::{CertificateDer, pem::PemObject};
        for cert in CertificateDer::pem_file_iter(&ca)
            .with_context(|| format!("read CITRUS_POOL_CA {}", Path::new(&ca).display()))?
        {
            roots.add(cert?)?;
        }
    }
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let tls = tokio_postgres_rustls::MakeRustlsConnect::new(config);
    let mut client = Client::connect(url, tls)
        .with_context(|| format!("connect to the pool {}", redact(url)))?;
    migrate(&mut client)?;
    Ok(client)
}

/// The pool's tables; any client creates them on first use.
/// The schema version this build writes; bump with every change below.
const SCHEMA_VERSION: i32 = 16;

/// The pool's tables. DDL takes exclusive table locks even when it changes
/// nothing, so it runs only when the recorded version is behind; every other
/// connection reads one row.
fn migrate(client: &mut Client) -> Result<()> {
    let current: Option<i32> = client
        .query_opt(
            "select version from citrus.meta where to_regclass('citrus.meta') is not null",
            &[],
        )
        .ok()
        .flatten()
        .map(|row| row.get(0));
    if current.is_some_and(|version| version >= SCHEMA_VERSION) {
        return Ok(());
    }
    client.batch_execute(
        &"begin;
        select pg_advisory_xact_lock(74657);
        create schema if not exists citrus;
        create table if not exists citrus.agents (
            name text primary key,
            labels text[] not null default '{}',
            container text[] not null default '{}',
            cpus integer not null default 0,
            share integer not null default 0,
            slots integer not null default 1,
            version text not null default '',
            state text not null default 'ready',
            running integer not null default 0,
            load real not null default 0,
            started timestamptz not null default now(),
            seen timestamptz not null default now()
        );
        create table if not exists citrus.runs (
            id text primary key,
            repo text not null,
            commit_sha text not null,
            ref_name text not null,
            version text not null,
            profile text not null default '',
            image jsonb,
            requester text not null default '',
            state text not null default 'open',
            created timestamptz not null default now(),
            closed timestamptz
        );
        create table if not exists citrus.jobs (
            run text not null references citrus.runs(id) on delete cascade,
            check_name text not null,
            requires text[] not null default '{}',
            state text not null default 'queued',
            agent text,
            claimed timestamptz,
            finished timestamptz,
            result text,
            seconds real,
            primary key (run, check_name)
        );
        create table if not exists citrus.events (
            id bigserial primary key,
            run text not null references citrus.runs(id) on delete cascade,
            agent text not null default '',
            line text not null,
            at timestamptz not null default now()
        );
        -- Readers follow by transaction, not by id: an id taken by a
        -- transaction that commits later would otherwise be skipped.
        alter table citrus.runs add column if not exists prepare text[] not null default '{}';
        alter table citrus.runs add column if not exists build_locks text[] not null default '{}';
        alter table citrus.runs add column if not exists expires timestamptz;
        -- How long no agent could take some queued check of the run, counted up to `shut_at`
        -- (null: at the last look some agent could take each of them).
        alter table citrus.runs add column if not exists shut_seconds double precision not null default 0;
        alter table citrus.runs add column if not exists shut_at timestamptz;
        -- What the agent's governor lets the pool use now (CPUs) and why it is below the share.
        alter table citrus.agents add column if not exists budget real not null default 0;
        alter table citrus.agents add column if not exists throttle text not null default '';
        alter table citrus.agents add column if not exists resources jsonb;
        alter table citrus.agents add column if not exists drain_until timestamptz;
        alter table citrus.agents add column if not exists drain_reason text not null default '';
        alter table citrus.jobs add column if not exists resource_class text;
        alter table citrus.jobs add column if not exists resource_jobs integer;
        alter table citrus.jobs add column if not exists budget_class text;
        alter table citrus.agents add column if not exists lock_status text not null default '';
        alter table citrus.events add column if not exists tx xid8 not null default pg_current_xact_id();
        create index if not exists events_by_run on citrus.events (run, id);
        create index if not exists jobs_queued on citrus.jobs (state) where state = 'queued';
        -- A check's #[outputs]: the files its passing run brings back (a tar).
        alter table citrus.jobs add column if not exists outputs text[] not null default '{}';
        alter table citrus.jobs add column if not exists output bytea;
        -- Release gates go first, and one slot per agent waits for them.
        alter table citrus.runs add column if not exists priority integer not null default 0;
        -- Citrus builds by commit and platform (`citrus pool publish`): agents
        -- and launchers take them instead of compiling a version each.
        create table if not exists citrus.binaries (
            commit_sha text not null,
            platform text not null,
            sha256 text not null,
            data bytea not null,
            created timestamptz not null default now(),
            primary key (commit_sha, platform)
        );
        -- How long a check usually takes (smoothed over its passes): the longest
        -- checks of a run start first, so a run ends with its longest check.
        create table if not exists citrus.durations (
            repo text not null,
            check_name text not null,
            seconds real not null,
            primary key (repo, check_name)
        );
        insert into citrus.durations (repo, check_name, seconds)
            select r.repo, j.check_name, avg(j.seconds)::real from citrus.jobs j
            join citrus.runs r on r.id = j.run
            where j.result = 'passed' and j.seconds is not null and j.finished > now() - interval '3 days'
            group by 1, 2 on conflict do nothing;
        -- The longest pass of the last 30 days (a cold cache): a check is
        -- hung only well past it. And how often the agent stopped a check as
        -- hung: a run tries its hung batch once more, then fails it.
        alter table citrus.durations add column if not exists longest real not null default 0;
        alter table citrus.durations add column if not exists longest_at timestamptz;
        alter table citrus.jobs add column if not exists hung integer not null default 0;
        update citrus.durations d set longest = m.seconds, longest_at = now()
            from (select r.repo, j.check_name, max(j.seconds)::real as seconds from citrus.jobs j
                  join citrus.runs r on r.id = j.run
                  where j.result = 'passed' and j.seconds is not null
                  group by 1, 2) m
            where d.repo = m.repo and d.check_name = m.check_name and d.longest_at is null;
        -- Checks an agent never takes (`--decline`, SQL like patterns): a
        -- requester treats a check every live agent declines as unservable.
        alter table citrus.agents add column if not exists decline text[] not null default '{}';
        -- Checks kept back on purpose (`citrus pool hold`): by whom, why and until when.
        create table if not exists citrus.holds (
            id text primary key,
            checks text[] not null,
            keep text[] not null default '{}',
            jobs integer not null default 0,
            reason text not null,
            owner text not null default '',
            created timestamptz not null default now(),
            until timestamptz not null
        );
        create table if not exists citrus.meta (version integer not null);
        delete from citrus.meta;
        insert into citrus.meta (version) values (SCHEMA_VERSION);
        commit;"
            .replace("SCHEMA_VERSION", &SCHEMA_VERSION.to_string()),
    )?;
    Ok(())
}

/// Checks of agents that stopped answering go back to the queue.
fn requeue_stale(client: &mut Client) -> Result<Vec<(String, String, String)>> {
    // Several requesters and agents do this at once: rows another one holds
    // are skipped, not waited for, so their locks never cross.
    let rows = retry(|| {
        client.query(
            "with stale as (
                 select j.run, j.check_name, j.agent from citrus.jobs j
                 where j.state = 'claimed' and not exists (
                     select 1 from citrus.agents a
                     where a.name = j.agent and a.seen > now() - make_interval(secs => $1))
                 order by j.run, j.check_name
                 for update of j skip locked)
             update citrus.jobs j set state = case when r.state = 'open' then 'queued' else 'done' end,
                 result = case when r.state = 'open' then j.result else 'cancelled' end,
                 finished = case when r.state = 'open' then j.finished else now() end,
                 agent = null, claimed = null
             from stale, citrus.runs r
             where j.run = stale.run and j.check_name = stale.check_name and r.id = j.run
             returning j.run, j.check_name, coalesce(stale.agent, '')",
            &[&(STALE_SECONDS as f64)],
        )
    })?;
    Ok(rows
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect())
}

/// A check runs this many times its usual (smoothed) duration, at least this
/// much longer, and half again its longest pass of the last 30 days before it
/// counts as hung; never before the floor. The clock runs only while the
/// check's own commands run: not while its batch waits for the checkout, nor
/// while it waits for a lane (`citrus lane run`). A check holding a lane with
/// a time limit is left to the lane until a margin past that limit.
const HUNG_FACTOR: f64 = 4.0;
const HUNG_MARGIN_SECONDS: f64 = 1200.0;
const HUNG_LONGEST_FACTOR: f64 = 1.5;
const HUNG_FLOOR_SECONDS: f64 = 1800.0;
const HUNG_LANE_MARGIN_SECONDS: f64 = 300.0;

/// How long a check may run before it counts as hung: `typical` its smoothed
/// duration, `longest` its longest recent pass, `lane_ttl` the time limit of a
/// lane it holds (0: none). `scale` shrinks the fixed margins (tests only).
pub(crate) fn hung_limit(typical: f64, longest: f64, lane_ttl: u64, scale: f64) -> f64 {
    let mut limit = (typical * HUNG_FACTOR)
        .max(typical + HUNG_MARGIN_SECONDS * scale)
        .max(longest * HUNG_LONGEST_FACTOR)
        .max(HUNG_FLOOR_SECONDS * scale);
    if lane_ttl > 0 {
        limit = limit.max(lane_ttl as f64 * scale + HUNG_LANE_MARGIN_SECONDS * scale);
    }
    limit
}

/// `CITRUS_HUNG_SCALE`: the hung watch's fixed times, scaled (tests).
fn hung_scale() -> f64 {
    std::env::var("CITRUS_HUNG_SCALE")
        .ok()
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|scale| *scale > 0.0)
        .unwrap_or(1.0)
}

/// The usual and the longest duration of `checks` (those with no pass yet are
/// never stopped as hung).
fn hung_norms(
    client: &mut Client,
    run: &RunRow,
    checks: &[String],
) -> Result<BTreeMap<String, (f64, f64)>> {
    Ok(client
        .query(
            "select check_name, seconds::float8, longest::float8 from citrus.durations
             where repo = $1 and check_name = any($2) and seconds > 0",
            &[&run.repo, &checks],
        )?
        .iter()
        .map(|row| (row.get(0), (row.get(1), row.get(2))))
        .collect())
}

/// One check's clock in a batch: it runs from `CITRUS_BEGIN` while the check
/// does not wait for a lane.
#[derive(Default)]
struct Clock {
    ran: f64,
    waited: f64,
    since: Option<Instant>,
    waiting: bool,
    lane_ttl: u64,
}

impl Clock {
    fn begin() -> Clock {
        Clock {
            since: Some(Instant::now()),
            ..Clock::default()
        }
    }

    /// Moves the clock to now; `waiting` says what the check does from now on.
    fn tick(&mut self, waiting: bool) {
        if let Some(since) = self.since {
            let spent = since.elapsed().as_secs_f64();
            if self.waiting {
                self.waited += spent;
            } else {
                self.ran += spent;
            }
        }
        self.since = Some(Instant::now());
        self.waiting = waiting;
    }
}

/// Postgres may abort one side of a lock conflict (deadlock, serialization):
/// that statement is safe to run again.
fn retry<T>(mut statement: impl FnMut() -> Result<T, postgres::Error>) -> Result<T> {
    let mut attempt = 0;
    loop {
        match statement() {
            Ok(value) => return Ok(value),
            Err(error)
                if attempt < 5
                    && error.code().is_some_and(|code| {
                        *code == postgres::error::SqlState::T_R_DEADLOCK_DETECTED
                            || *code == postgres::error::SqlState::T_R_SERIALIZATION_FAILURE
                    }) =>
            {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(50 * attempt));
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn notify(client: &mut Client, channel: &str, payload: &str) -> Result<()> {
    client.execute("select pg_notify($1, $2)", &[&channel, &payload])?;
    Ok(())
}

// ---------------------------------------------------------------- requester

/// What one check needs from an agent: `#[meta(linux = true)]` and
/// `#[meta(requires = [...])]`.
pub fn requirements(
    target: &crate::manifest::Target,
    services: &[crate::model::Service],
) -> Vec<String> {
    let mut needs = Vec::new();
    // A service can need a kind of machine (a node's disk, a browser).
    for service in services {
        if target.resources.contains(&service.name) {
            needs.extend(service.requires.iter().cloned());
        }
    }
    if target.extensions.get("linux") == Some(&serde_json::Value::Bool(true)) {
        needs.push("linux".to_owned());
    }
    if let Some(serde_json::Value::Array(items)) = target.extensions.get("requires") {
        needs.extend(
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned)),
        );
    }
    needs.sort();
    needs.dedup();
    needs
}

/// The working tree as a commit (uncommitted changes included; ignored and
/// `#![private]` paths left out), pushed where the agents fetch it.
pub fn snapshot(repo: &crate::repo::Repo, run: &str) -> Result<(String, String, String)> {
    let remote = std::env::var("CITRUS_POOL_REMOTE")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "origin".into());
    let url = repo
        .git(&["remote", "get-url", &remote])
        .with_context(|| format!("the pool fetches snapshots from the `{remote}` remote"))?
        .trim()
        .to_owned();
    let tmp = repo.state_dir().join("tmp");
    crate::repo::private_dir(&tmp)?;
    let index = tmp.join(format!("pool-index-{run}"));
    let _ = std::fs::remove_file(&index);
    let git = |args: &[&str]| -> Result<String> {
        let output = crate::repo::git()
            .args(args)
            .current_dir(&repo.root)
            .env("GIT_INDEX_FILE", &index)
            .env("GIT_AUTHOR_NAME", "citrus")
            .env("GIT_AUTHOR_EMAIL", "citrus@invalid")
            .env("GIT_COMMITTER_NAME", "citrus")
            .env("GIT_COMMITTER_EMAIL", "citrus@invalid")
            .stdin(Stdio::null())
            .output()?;
        if !output.status.success() {
            bail!(
                "git {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    let head = git(&["rev-parse", "--verify", "-q", "HEAD"]).ok();
    // A copy of the worktree's index keeps its stat data: `git add -A` then
    // hashes only what changed, not every file.
    let current = repo.git(&["rev-parse", "--path-format=absolute", "--git-path", "index"]);
    let copied = current
        .ok()
        .map(|path| PathBuf::from(path.trim()))
        .filter(|path| path.is_file())
        .is_some_and(|path| std::fs::copy(path, &index).is_ok());
    if !copied {
        match &head {
            Some(_) => git(&["read-tree", "HEAD"])?,
            None => git(&["read-tree", "--empty"])?,
        };
    }
    git(&["add", "-A", "--", "."])?;
    let private: Vec<String> = repo
        .config
        .run
        .private
        .iter()
        .map(|glob| format!(":(glob){glob}"))
        .collect();
    if !private.is_empty() {
        let mut args = vec!["rm", "-r", "-q", "--cached", "--ignore-unmatch", "--"];
        args.extend(private.iter().map(String::as_str));
        git(&args)?;
    }
    let tree = git(&["write-tree"])?;
    let message = format!("citrus pool run {run}");
    let mut args = vec!["commit-tree", tree.as_str(), "-m", message.as_str()];
    if let Some(head) = &head {
        args.extend(["-p", head.as_str()]);
    }
    let commit = git(&args)?;
    let _ = std::fs::remove_file(&index);
    let refname = format!("refs/citrus/runs/{run}");
    git(&[
        "push",
        "--quiet",
        "--no-verify",
        &remote,
        &format!("{commit}:{refname}"),
    ])?;
    Ok((url, commit, refname))
}

fn delete_ref(repo: &crate::repo::Repo, refname: &str) {
    let remote = std::env::var("CITRUS_POOL_REMOTE")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "origin".into());
    let _ = crate::repo::git()
        .args([
            "push",
            "--quiet",
            "--no-verify",
            &remote,
            &format!(":{refname}"),
        ])
        .current_dir(&repo.root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Queue `checks` of run `id` and feed the agents' lines to `on_line` until
/// every check has a result. Returns the suite's exit code.
pub fn run(
    context: &crate::exec::Context,
    id: &str,
    checks: &[String],
    on_line: &mut dyn FnMut(String) -> Result<()>,
) -> Result<i64> {
    let url = url().context("no pool: set CITRUS_POOL or ~/.config/citrus/pool")?;
    // CITRUS_POOL_EXECUTOR=self: every agent runs its own build (tests, one-machine pools).
    let own_builds = std::env::var("CITRUS_POOL_EXECUTOR").as_deref() == Ok("self");
    if !own_builds && (VERSION == "unknown" || VERSION.ends_with("-dirty")) {
        bail!(
            "this Citrus build ({VERSION}) is not a commit agents can fetch; build Citrus from a clean checkout"
        );
    }
    let mut client = connect(&url)?;
    // Queued before (a worker that stopped): follow it, from its first line.
    if let Some(row) = client.query_opt("select ref_name from citrus.runs where id = $1", &[&id])? {
        let refname: String = row.get(0);
        on_line(format!("CITRUS_STAGE following {id} in the pool again"))?;
        let outcome = follow(&mut client, id, Lost::new(context, id), on_line);
        let _ = client.execute(
            "update citrus.runs set state = 'closed', closed = now() where id = $1 and state = 'open'",
            &[&id],
        );
        delete_ref(&context.repo, &refname);
        return outcome;
    }
    on_line(format!(
        "CITRUS_STAGE recording the snapshot for the pool {}",
        redact(&url)
    ))?;
    let (repo, commit, refname) = snapshot(&context.repo, id)?;
    let native_lane = context.store.fact(&format!("native-lane:{id}"))?.is_some();
    let image = context
        .repo
        .config
        .run
        .image
        .as_ref()
        .filter(|_| !native_lane)
        .map(serde_json::to_value)
        .transpose()?;
    let profile = context.repo.config.plan.profile.clone().unwrap_or_default();
    let prepare = context.repo.config.run.prepare.clone();
    let services: &[crate::model::Service] = context
        .project
        .as_ref()
        .map_or(&[], |project| project.services.as_slice());
    let needs_macos = checks.iter().any(|name| {
        context.manifest.targets.get(name).is_some_and(|target| {
            requirements(target, services)
                .iter()
                .any(|label| label == "macos")
        })
    });
    let build_locks = context
        .project
        .iter()
        .flat_map(|project| &project.lanes)
        // A shared policy may advertise Xcode even for a run consisting only
        // of Linux checks. Those checks can use a handoff without retaking it.
        .filter(|lane| lane.name != "mac-xcode" || needs_macos)
        .filter_map(|lane| lane.legacy_lock.as_deref())
        .collect::<Vec<_>>();
    // CITRUS_RUN_PRIORITY: a release's gate (above 0) goes before other runs.
    let priority: i32 = std::env::var("CITRUS_RUN_PRIORITY")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| {
            if std::env::var_os("CITRUS_RELEASE_ID").is_some() {
                crate::lanes::RELEASE_GATE
            } else {
                0
            }
        });
    {
        let mut tx = client.transaction()?;
        tx.execute(
            "insert into citrus.runs (id, repo, commit_sha, ref_name, version, profile, image, requester, prepare, priority, build_locks)
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
            &[&id, &repo, &commit, &refname, &VERSION, &profile, &image, &crate::exec::agent(), &prepare, &priority, &build_locks],
        )?;
        for check in checks {
            let mut needs = context
                .manifest
                .targets
                .get(check)
                .map(|target| requirements(target, services))
                .unwrap_or_default();
            if native_lane
                && let Some(target) = context.manifest.targets.get(check)
                && let [step] = target.steps.as_slice()
                && let crate::model::Work::Process { argv, .. } = &step.work
                && let Some(tool) = native_check_tool(argv)
            {
                needs.push(tool.to_owned());
            }
            let outputs = context
                .manifest
                .targets
                .get(check)
                .map(|target| target.outputs.clone())
                .unwrap_or_default();
            let (class, budget_class, jobs) =
                context
                    .manifest
                    .targets
                    .get(check)
                    .map_or((None, None, None), |target| {
                        let mut words = target.resources.clone();
                        for step in &target.steps {
                            if let crate::model::Work::Process { argv, .. } = &step.work {
                                words.extend(argv.iter().cloned());
                            }
                        }
                        (
                            Some(crate::admission::class("heavy", &words.join(" "))),
                            Some(crate::resource_budget::class(
                                "heavy",
                                check,
                                &words.join(" "),
                            )),
                            crate::resource_budget::declared_jobs(&words)
                                .map(|jobs| jobs.min(i32::MAX as usize) as i32),
                        )
                    });
            tx.execute(
                "insert into citrus.jobs (run, check_name, requires, outputs,resource_class,resource_jobs,budget_class) values ($1, $2, $3, $4,$5,$6,$7)",
                &[&id, check, &needs, &outputs,&class,&jobs,&budget_class],
            )?;
        }
        tx.execute("select pg_notify('citrus_jobs', $1)", &[&id])?;
        tx.commit()?;
    }
    context.store.set_fact(&format!("pool:{id}"), &refname)?;
    on_line(format!("CITRUS_WAIT pool · {} checks queued", checks.len()))?;
    let outcome = follow(&mut client, id, Lost::new(context, id), on_line);
    if outcome.is_ok() {
        bring_back(&mut client, id, &context.repo.root, on_line)?;
    }
    if outcome.is_err() {
        let _ = client.execute(
            "update citrus.runs set state = 'cancelled', closed = now() where id = $1 and state = 'open'",
            &[&id],
        );
    }
    let _ = client.execute(
        "update citrus.runs set state = 'closed', closed = now() where id = $1 and state = 'open'",
        &[&id],
    );
    delete_ref(&context.repo, &refname);
    outcome
}

/// Unpack the #[outputs] of the passed checks of run `id` into `root`.
fn bring_back(
    client: &mut Client,
    id: &str,
    root: &Path,
    on_line: &mut dyn FnMut(String) -> Result<()>,
) -> Result<()> {
    for row in client.query(
        "select check_name, output from citrus.jobs where run = $1 and output is not null and result = 'passed'",
        &[&id],
    )? {
        let (check, data): (String, Vec<u8>) = (row.get(0), row.get(1));
        let mut tar = Command::new("tar")
            .args(["-x", "-f", "-", "-C"])
            .arg(root)
            .stdin(Stdio::piped())
            .spawn()
            .context("tar unpacks the outputs")?;
        std::io::Write::write_all(tar.stdin.as_mut().context("stdin")?, &data)?;
        drop(tar.stdin.take());
        if !tar.wait()?.success() {
            bail!("could not unpack the outputs of {check}");
        }
        on_line(format!("CITRUS_STAGE {check}: its outputs are in the tree"))?;
    }
    Ok(())
}

/// The files of a finished check's #[outputs] in its tree, as a tar.
fn pack_outputs(tree: &Path, globs: &[String]) -> Result<Option<Vec<u8>>> {
    let list = crate::manifest::GlobList::new(globs)?;
    let output = Command::new("git")
        .arg("-C")
        .arg(tree)
        .args(["ls-files", "-co", "--exclude-standard", "-z"])
        .output()?;
    let files: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter(|path| !path.is_empty() && list.matches(path) && tree.join(path).is_file())
        .map(str::to_owned)
        .collect();
    if files.is_empty() {
        return Ok(None);
    }
    let output = Command::new("tar")
        .args(["-c", "-f", "-", "-C"])
        .arg(tree)
        .args(&files)
        .output()?;
    if !output.status.success() {
        bail!("tar could not pack the outputs");
    }
    Ok(Some(output.stdout))
}

/// Drops the heavy checks of a run whose result its cheap failures already
/// made worthless ([`crate::sched::result_lost`]): queued ones never start, and
/// an agent stops a running one when it sees it is no longer its own.
struct Lost<'a> {
    context: &'a crate::exec::Context,
    changed: Vec<String>,
    /// Failed checks already looked at.
    seen: BTreeSet<String>,
}

impl<'a> Lost<'a> {
    fn new(context: &'a crate::exec::Context, id: &str) -> Lost<'a> {
        let repo = &context.repo;
        let base = context
            .store
            .run(id)
            .ok()
            .flatten()
            .and_then(|run| run.base)
            .unwrap_or_else(|| repo.config.plan.base.clone());
        let fork = crate::plan::fork_point(repo, &base);
        Lost {
            context,
            changed: crate::plan::changed_paths(repo, &fork).unwrap_or_default(),
            seen: BTreeSet::new(),
        }
    }

    fn drop_checks(
        &mut self,
        client: &mut Client,
        id: &str,
        on_line: &mut dyn FnMut(String) -> Result<()>,
    ) -> Result<()> {
        let targets = &self.context.manifest.targets;
        let failed = client.query(
            "select j.check_name, coalesce(j.agent, ''), coalesce(d.seconds <= $2, false),
                 (select coalesce(string_agg(e.line, chr(10)), '') from citrus.events e
                  where e.run = j.run and e.agent = j.agent and e.at between j.claimed and j.finished)
             from citrus.jobs j join citrus.runs r on r.id = j.run
             left join citrus.durations d on d.repo = r.repo and d.check_name = j.check_name
             where j.run = $1 and j.state = 'done' and j.result = 'failed'
               and not (j.check_name = any($3))",
            &[
                &id,
                &(crate::sched::CHEAP_SECONDS as f32),
                &self.seen.iter().cloned().collect::<Vec<_>>(),
            ],
        )?;
        for row in failed {
            let (check, cheap, output): (String, bool, String) =
                (row.get(0), row.get(2), row.get(3));
            self.seen.insert(check.clone());
            let Some(target) = targets.get(&check).filter(|_| cheap) else {
                continue;
            };
            let fault: Vec<String> = self
                .changed
                .iter()
                .filter(|path| target.reads(path))
                .cloned()
                .collect();
            let named: Vec<String> = fault
                .iter()
                .filter(|path| output.contains(path.as_str()))
                .cloned()
                .collect();
            let heavy = client.query(
                "select j.check_name from citrus.jobs j join citrus.runs r on r.id = j.run
                 join citrus.durations d on d.repo = r.repo and d.check_name = j.check_name
                 where j.run = $1 and j.state in ('queued', 'claimed') and d.seconds > $2
                 order by 1",
                &[&id, &(crate::sched::CHEAP_SECONDS as f32)],
            )?;
            let lost: Vec<String> = heavy
                .iter()
                .map(|row| row.get::<_, String>(0))
                .filter(|name| {
                    targets.get(name).is_some_and(|heavy| {
                        crate::sched::result_lost(&fault, &named, heavy.cache, |path| {
                            heavy.reads(path)
                        })
                    })
                })
                .collect();
            if lost.is_empty() {
                continue;
            }
            let dropped: Vec<String> = client
                .query(
                    "update citrus.jobs set state = 'done', result = 'cancelled', finished = now()
                     where run = $1 and check_name = any($2) and state in ('queued', 'claimed')
                     returning check_name",
                    &[&id, &lost],
                )?
                .iter()
                .map(|row| row.get(0))
                .collect();
            if !dropped.is_empty() {
                notify(client, "citrus_jobs", id)?;
                on_line(format!(
                    "CITRUS_STAGE {check} failed and its fix changes what {} read: not run now",
                    dropped.join(", ")
                ))?;
            }
        }
        Ok(())
    }
}

fn follow(
    client: &mut Client,
    id: &str,
    mut lost: Lost<'_>,
    on_line: &mut dyn FnMut(String) -> Result<()>,
) -> Result<i64> {
    client.batch_execute("listen citrus_events")?;
    // Every transaction below the snapshot's xmin has ended: lines of
    // transactions in [cursor, xmin) are final and read once, in order.
    let mut cursor = "0".to_owned();
    let mut assigned = false;
    let mut checked = Instant::now() - Duration::from_secs(60);
    loop {
        let horizon: String = client
            .query_one("select pg_snapshot_xmin(pg_current_snapshot())::text", &[])?
            .get(0);
        for row in client.query(
            "select line from citrus.events
             where run = $1 and tx >= $2::text::xid8 and tx < $3::text::xid8 order by tx, id",
            &[&id, &cursor, &horizon],
        )? {
            let line: String = row.get(0);
            // A short assignment can start and finish between two polls.
            assigned |= line == "CITRUS_RUNNING";
            on_line(line)?;
        }
        cursor = horizon;
        if checked.elapsed() >= Duration::from_secs(5) {
            checked = Instant::now();
            for (run, check, agent) in requeue_stale(client)? {
                if run == id {
                    on_line(format!(
                        "CITRUS_STAGE {check} back in the queue: agent {agent} stopped answering"
                    ))?;
                }
            }
        }
        // A run cancelled or closed in the pool (from any machine) ends here
        // too: what is still queued for it never starts.
        let state: Option<String> = client
            .query_opt("select state from citrus.runs where id = $1", &[&id])?
            .map(|row| row.get(0));
        if state.as_deref() != Some("open") {
            let dropped = client.execute(
                "update citrus.jobs set state = 'done', result = 'cancelled', finished = now()
                 where run = $1 and state = 'queued'",
                &[&id],
            )?;
            if dropped > 0 {
                on_line(format!(
                    "CITRUS_STAGE the pool run is {}: {dropped} queued checks dropped",
                    state.as_deref().unwrap_or("gone")
                ))?;
            }
            if state.is_none() {
                return Ok(3);
            }
        }
        lost.drop_checks(client, id, on_line)?;
        let jobs = client.query_one(
            "select count(*), count(*) filter (where state = 'claimed')
             from citrus.jobs where run = $1 and state in ('queued', 'claimed')",
            &[&id],
        )?;
        let open: i64 = jobs.get(0);
        let claimed: i64 = jobs.get(1);
        // Execute emits CITRUS_RUNNING for each batch. Restore waiting
        // between batches only after the last concurrent worker lets go.
        if assigned && claimed == 0 && open > 0 {
            on_line(format!("CITRUS_WAIT pool · {open} checks queued"))?;
        }
        assigned = claimed > 0;
        if open == 0 {
            // Lines written after the last check settled.
            // Agents settle a check after its lines commit: nothing is in flight.
            for row in client.query(
                "select line from citrus.events where run = $1 and tx >= $2::text::xid8 order by tx, id",
                &[&id, &cursor],
            )? {
                on_line(row.get(0))?;
            }
            let failed: i64 = client
                .query_one(
                    "select count(*) from citrus.jobs where run = $1 and coalesce(result, '') <> 'passed'",
                    &[&id],
                )?
                .get(0);
            return Ok(i64::from(failed > 0));
        }
        // Woken by an agent's lines, or look again in a second.
        let _ = client
            .notifications()
            .timeout_iter(Duration::from_secs(1))
            .next()?;
        while client.notifications().iter().next()?.is_some() {}
    }
}

/// `citrus cancel` of a pool run: queued checks are dropped, agents stop theirs.
pub fn cancel(id: &str) -> Result<()> {
    let Some(url) = url() else { return Ok(()) };
    let mut client = connect(&url)?;
    client.execute(
        "update citrus.runs set state = 'cancelled', closed = now() where id = $1 and state = 'open'",
        &[&id],
    )?;
    client.execute(
        "update citrus.jobs set state = 'done', result = 'cancelled', finished = now()
         where run = $1 and state = 'queued'",
        &[&id],
    )?;
    notify(&mut client, "citrus_jobs", id)
}

/// Wait for an agent and run time of pool checks by priority over `days`.
pub fn queue_times(days: u64) -> Result<Vec<crate::lanes::Times>> {
    let Some(url) = url() else {
        return Ok(Vec::new());
    };
    let mut client = connect(&url)?;
    let rows = client.query(
        "select r.priority, count(*),
                coalesce(avg(extract(epoch from j.claimed - r.created)), 0)::float8,
                coalesce(max(extract(epoch from j.claimed - r.created)), 0)::float8,
                coalesce(avg(j.seconds), 0)::float8, coalesce(max(j.seconds), 0)::float8
         from citrus.jobs j join citrus.runs r on r.id = j.run
         where j.claimed is not null and r.created > now() - make_interval(days => $1)
         group by 1 order by 1 desc",
        &[&(days as i32)],
    )?;
    let mut times: Vec<crate::lanes::Times> = Vec::new();
    for row in rows {
        let priority: i32 = row.get(0);
        let count: i64 = row.get(1);
        let name = crate::lanes::priority_name(priority);
        let (wait_avg, wait_max, run_avg, run_max): (f64, f64, f64, f64) =
            (row.get(2), row.get(3), row.get(4), row.get(5));
        if let Some(known) = times.iter_mut().find(|known| known.priority == name) {
            let total = (known.count as f64) + count as f64;
            known.wait_avg =
                (known.wait_avg * known.count as f64 + wait_avg * count as f64) / total;
            known.run_avg = (known.run_avg * known.count as f64 + run_avg * count as f64) / total;
            known.wait_max = known.wait_max.max(wait_max);
            known.run_max = known.run_max.max(run_max);
            known.count += count as usize;
            continue;
        }
        times.push(crate::lanes::Times {
            lane: "pool".into(),
            priority: name.to_owned(),
            count: count as usize,
            lost: 0,
            wait_avg,
            wait_max,
            run_avg,
            run_max,
        });
    }
    Ok(times)
}

// ---------------------------------------------------------------- overview

/// What somebody said when draining an agent. The term only tells the others when to expect it
/// back: at that moment a release or a measurement may run, so nothing opens by itself.
#[derive(Debug, serde::Serialize)]
pub struct Drain {
    /// Unix seconds.
    pub until: Option<f64>,
    pub reason: String,
    pub overdue: bool,
}

impl Drain {
    fn new(until: Option<f64>, reason: String, now: f64) -> Drain {
        Drain {
            overdue: until.is_some_and(|until| until < now),
            until,
            reason,
        }
    }

    /// Nothing when neither a term nor a reason was given.
    pub fn note(&self, name: &str, now: f64) -> Option<String> {
        let mut said = match self.until {
            Some(until) if self.overdue => format!(
                "drained until {}, {} min overdue: `citrus pool resume {name}` opens it",
                crate::booking::day_clock(until, now),
                ((now - until) / 60.0) as i64
            ),
            Some(until) => format!("drained until {}", crate::booking::day_clock(until, now)),
            None if self.reason.is_empty() => return None,
            None => "drained".to_owned(),
        };
        if !self.reason.is_empty() {
            said.push_str(" · ");
            said.push_str(&self.reason);
        }
        Some(said)
    }
}

#[derive(Debug, serde::Serialize)]
pub struct AgentRow {
    pub name: String,
    pub labels: Vec<String>,
    pub container: Vec<String>,
    pub cpus: i32,
    pub share: i32,
    pub slots: i32,
    pub state: String,
    pub running: i32,
    pub load: f32,
    pub budget: f32,
    pub throttle: String,
    pub lock_status: String,
    pub resources: Option<crate::admission::Status>,
    pub version: String,
    pub seen_seconds: f64,
    /// Set while the agent is drained.
    pub drain: Option<Drain>,
}

#[derive(Debug, serde::Serialize)]
pub struct Overview {
    pub pool: String,
    pub agents: Vec<AgentRow>,
    pub queued: i64,
    pub waits: crate::admission::Waits,
    pub running: Vec<(String, String, String)>,
    /// Open holds (`citrus pool hold`).
    pub holds: Vec<Hold>,
    /// Queued checks a hold covers: they wait on purpose.
    pub held: i64,
    /// Queued checks no agent of the last day can take, for whatever they require.
    pub no_agent: Vec<Unserved>,
}

/// Checks kept back on purpose.
#[derive(Debug, serde::Serialize)]
pub struct Hold {
    pub id: String,
    pub checks: Vec<String>,
    pub keep: Vec<String>,
    /// How many of them may run at once.
    pub jobs: i32,
    pub reason: String,
    pub owner: String,
    pub minutes_left: f64,
    pub waiting: i64,
}

#[derive(Debug, serde::Serialize)]
pub struct Unserved {
    pub run: String,
    pub check: String,
    pub requires: Vec<String>,
    pub waited_seconds: f64,
}

/// The longest hold: a night. Whoever needs more opens it again.
pub const HOLD_MINUTES: u32 = 8 * 60;

/// `citrus pool hold`: agents take none of `checks` (SQL `like` patterns), or
/// at most `jobs` at once, for `minutes`. It ends by itself, so nothing stays
/// behind a script that stopped. 24.12 checks were parked with a label no
/// machine has: five of them waited six hours after the script had ended.
pub fn hold(
    checks: &[String],
    keep: &[String],
    jobs: u32,
    minutes: u32,
    reason: &str,
) -> Result<String> {
    if checks.is_empty() {
        bail!("say which checks: citrus pool hold 'userbot.%' --minutes 30 --reason \"…\"");
    }
    if reason.trim().is_empty() {
        bail!("say why: the others see the reason in `citrus pool`");
    }
    if !(1..=HOLD_MINUTES).contains(&minutes) {
        bail!("a hold lasts 1 to {HOLD_MINUTES} minutes");
    }
    let url = url().context("no pool: set CITRUS_POOL or ~/.config/citrus/pool")?;
    let mut client = connect(&url)?;
    let id = format!("h-{}", crate::lanes::new_id());
    let owner = std::env::current_dir()
        .map(|dir| dir.display().to_string())
        .unwrap_or_default();
    client.execute(
        "insert into citrus.holds (id, checks, keep, jobs, reason, owner, until)
         values ($1, $2, $3, $4, $5, $6, now() + make_interval(mins => $7))",
        &[
            &id,
            &checks,
            &keep,
            &i32::try_from(jobs)?,
            &reason.trim(),
            &owner,
            &i32::try_from(minutes)?,
        ],
    )?;
    Ok(id)
}

/// `citrus pool unhold ID`. The row stays as a record of the night.
pub fn unhold(id: &str) -> Result<()> {
    let url = url().context("no pool: set CITRUS_POOL or ~/.config/citrus/pool")?;
    let mut client = connect(&url)?;
    let ended = client.execute(
        "update citrus.holds set until = now() where id = $1 and until > now()",
        &[&id],
    )?;
    if ended == 0 {
        bail!("no open hold `{id}` (`citrus pool` lists them)");
    }
    notify(&mut client, "citrus_jobs", id)
}

fn open_holds(client: &mut Client) -> Result<Vec<Hold>> {
    Ok(client
        .query(
            "select h.id, h.checks, h.keep, h.jobs, h.reason, h.owner,
                    extract(epoch from h.until - now())::float8 / 60,
                    (select count(*) from citrus.jobs j join citrus.runs r on r.id = j.run
                     where j.state = 'queued' and r.state = 'open' and r.priority < 50
                       and j.check_name like any(h.checks)
                       and not (r.id like any(h.keep) or r.ref_name like any(h.keep)))
             from citrus.holds h where h.until > now() order by h.created",
            &[],
        )?
        .iter()
        .map(|row| Hold {
            id: row.get(0),
            checks: row.get(1),
            keep: row.get(2),
            jobs: row.get(3),
            reason: row.get(4),
            owner: row.get(5),
            minutes_left: row.get(6),
            waiting: row.get(7),
        })
        .collect())
}

/// Queued checks whose requirements no agent seen within a day offers.
fn unserved(client: &mut Client, agents: &[AgentRow]) -> Result<Vec<Unserved>> {
    let queued = client.query(
        "select j.run, j.check_name, j.requires,
                extract(epoch from now() - r.created)::float8
         from citrus.jobs j join citrus.runs r on r.id = j.run
         where j.state = 'queued' and r.state = 'open' order by r.created, j.check_name",
        &[],
    )?;
    Ok(queued
        .iter()
        .map(|row| Unserved {
            run: row.get(0),
            check: row.get(1),
            requires: row.get(2),
            waited_seconds: row.get(3),
        })
        .filter(|check| {
            !agents
                .iter()
                .any(|agent| agent_fits(&check.requires, &agent.labels, &agent.container))
        })
        .collect())
}

pub fn overview() -> Result<Overview> {
    let url = url().context("no pool: set CITRUS_POOL or ~/.config/citrus/pool")?;
    let mut client = connect(&url)?;
    let agents: Vec<AgentRow> = client
        .query(
            "select name, labels, container, cpus, share, slots, state, running, load, version,
                    extract(epoch from now() - seen)::float8, budget, throttle, lock_status, resources,
                    extract(epoch from drain_until)::float8, drain_reason,
                    extract(epoch from now())::float8
             from citrus.agents
             where state <> 'gone' or seen > now() - interval '1 day' order by name",
            &[],
        )?
        .iter()
        .map(|row| AgentRow {
            name: row.get(0),
            labels: row.get(1),
            container: row.get(2),
            cpus: row.get(3),
            share: row.get(4),
            slots: row.get(5),
            state: row.get(6),
            running: row.get(7),
            load: row.get(8),
            version: row.get(9),
            seen_seconds: row.get(10),
            budget: row.get(11),
            throttle: row.get(12),
            lock_status: row.get(13),
            resources: row.get::<_, Option<serde_json::Value>>(14)
                .and_then(|v| serde_json::from_value(v).ok()),
            drain: (row.get::<_, &str>(6) == "draining")
                .then(|| Drain::new(row.get(15), row.get(16), row.get(17))),
        })
        .collect();
    let queued: i64 = client
        .query_one(
            "select count(*) from citrus.jobs where state = 'queued'",
            &[],
        )?
        .get(0);
    let running = client
        .query(
            "select run, check_name, coalesce(agent, '') from citrus.jobs
             where state = 'claimed' order by claimed",
            &[],
        )?
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect();
    let waits = client
        .query(
            &format!(
                "select {JOB_CLASS},count(*),extract(epoch from now()-min(r.created))::float8
        from citrus.jobs j join citrus.runs r on r.id=j.run
        where j.state='queued' and r.state='open' group by 1"
            ),
            &[],
        )?
        .iter()
        .map(|r| {
            (
                r.get(0),
                crate::admission::Wait {
                    count: r.get(1),
                    oldest_seconds: r.get(2),
                },
            )
        })
        .collect();
    let holds = open_holds(&mut client)?;
    let held: i64 = client
        .query_one(
            &format!(
                "select count(*) from citrus.jobs j join citrus.runs r on r.id = j.run
                 where j.state = 'queued' and r.state = 'open' and {UNDER_HOLD}"
            ),
            &[],
        )?
        .get(0);
    let no_agent = unserved(&mut client, &agents)?;
    Ok(Overview {
        holds,
        held,
        no_agent,
        waits,
        pool: redact(&url),
        agents,
        queued,
        running,
    })
}

/// Active lock handoffs for `citrus status` (including paused agents).
pub fn lock_status() -> Vec<(String, String)> {
    let Some(mut client) = url().and_then(|url| connect(&url).ok()) else {
        return Vec::new();
    };
    client
        .query(
            "select name, lock_status from citrus.agents
             where state = 'ready' and seen > now() - make_interval(secs => $1)
               and lock_status <> '' order by name",
            &[&(STALE_SECONDS as f64)],
        )
        .unwrap_or_default()
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect()
}

/// `citrus pool drain NAME [--until … --reason …]` / `resume NAME`: `until` in Unix seconds.
/// Each call says all anew: a term given before does not outlive it.
pub fn set_agent_state(name: &str, state: &str, until: Option<f64>, reason: &str) -> Result<()> {
    let url = url().context("no pool: set CITRUS_POOL or ~/.config/citrus/pool")?;
    let mut client = connect(&url)?;
    let changed = client.execute(
        "update citrus.agents set state = $2, drain_until = to_timestamp($3), drain_reason = $4
         where name = $1",
        &[&name, &state, &until, &reason],
    )?;
    if changed == 0 {
        bail!("no agent `{name}` in the pool (`citrus pool` lists them)");
    }
    Ok(())
}

// ---------------------------------------------------------------- agent

#[derive(Debug, Clone)]
pub struct AgentOptions {
    pub name: Option<String>,
    pub share: Option<usize>,
    pub slots: Option<usize>,
    pub labels: Vec<String>,
    /// Run image runs natively when this machine has no Docker.
    pub native: bool,
    /// Exit after this many seconds without work (tests, one-off helpers).
    pub idle_exit: Option<u64>,
    /// Locks that pause or limit new checks (a release build owning this machine).
    pub pause_while_locked: Vec<PathBuf>,
    pub lock_wait_seconds: u32,
    pub lock_handoff_decline: Vec<String>,
    pub locked_headroom: Option<LockedHeadroom>,
    /// Keep the share fixed instead of adapting to the machine's other load.
    pub fixed: bool,
    /// The least CPUs the pool keeps under pressure (default 1).
    pub min_cpus: Option<f64>,
    /// Write bandwidth cap for the pool's cgroup on the cache disk, MiB/s.
    pub io_mib: Option<f64>,
    /// Checks (SQL `like` patterns) this agent does not take, whatever the requester asked.
    pub decline: Vec<String>,
    /// Fraction of the machine the pool and the rest may use together (default 0.8).
    pub target_util: Option<f64>,
    /// The most disk the Cargo target directories of the slots may use together (GiB, default 200).
    pub cache_gib: Option<u64>,
    pub cargo_target_gib: u64,
    pub cargo_target_min_free_gib: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct LockedHeadroom {
    pub idle_cpus: u32,
    pub free_gib: u64,
}

impl LockedHeadroom {
    #[cfg_attr(not(test), allow(dead_code))]
    fn allows(self, cpus: usize, load: Option<f64>, free_gib: Option<u64>) -> bool {
        load.is_some_and(|load| {
            load.is_finite() && load >= 0.0 && cpus as f64 - load >= f64::from(self.idle_cpus)
        }) && free_gib.is_some_and(|free| free >= self.free_gib)
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn available_memory_gib() -> Option<u64> {
    let stats = std::fs::read_to_string("/proc/meminfo").ok()?;
    let available = stats
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    Some(available.split_whitespace().next()?.parse::<u64>().ok()? / (1 << 20))
}

#[cfg(target_os = "macos")]
pub(crate) fn available_memory_gib() -> Option<u64> {
    let output = Command::new("/usr/bin/vm_stat")
        .env("LC_ALL", "C")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    vm_stat_available_gib(std::str::from_utf8(&output.stdout).ok()?)
}

pub(crate) fn vm_stat_available_gib(stats: &str) -> Option<u64> {
    let page_size = stats
        .lines()
        .next()?
        .split_once("page size of ")?
        .1
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?;
    let available_pages = [
        "Pages free:",
        "Pages inactive:",
        "Pages speculative:",
        "Pages purgeable:",
    ]
    .into_iter()
    .try_fold(0u64, |total, label| {
        let pages = stats
            .lines()
            .find_map(|line| line.strip_prefix(label))?
            .trim()
            .strip_suffix('.')?
            .parse::<u64>()
            .ok()?;
        total.checked_add(pages)
    })?;
    Some(available_pages.checked_mul(page_size)? / (1 << 30))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn available_memory_gib() -> Option<u64> {
    None
}

#[derive(Clone)]
struct Machine {
    name: String,
    cpus: usize,
    share: usize,
    slots: usize,
    labels: Vec<String>,
    container: Vec<String>,
    docker: bool,
    native: bool,
    cache: PathBuf,
    cargo_target_gib: u64,
    cargo_target_min_free_gib: u64,
    /// SQL `like` patterns of checks this agent never takes.
    decline: Vec<String>,
}

fn arch() -> &'static str {
    std::env::consts::ARCH
}

fn os_label() -> &'static str {
    std::env::consts::OS
}

/// `linux/aarch64` of the Docker engine, if one answers.
fn docker_platform() -> Option<String> {
    let output = Command::new("docker")
        .args(["info", "--format", "{{.OSType}}/{{.Architecture}}"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let (os, arch) = text.split_once('/')?;
    let arch = match arch {
        "arm64" => "aarch64",
        "amd64" => "x86_64",
        other => other,
    };
    Some(format!("{os}/{arch}"))
}

fn hostname() -> String {
    let mut buffer = [0u8; 256];
    // SAFETY: gethostname writes at most `len` bytes into the buffer.
    let ok = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) } == 0;
    let end = buffer.iter().position(|byte| *byte == 0).unwrap_or(0);
    if ok && end > 0 {
        String::from_utf8_lossy(&buffer[..end])
            .split('.')
            .next()
            .unwrap_or("agent")
            .to_owned()
    } else {
        "agent".into()
    }
}

pub(crate) fn load_average() -> Option<f64> {
    let mut value = 0.0;
    // SAFETY: getloadavg writes at most one double into value.
    let read = unsafe { libc::getloadavg(&mut value, 1) };
    (read == 1).then_some(value)
}

/// HOME, or the account's home directory when a service manager leaves it unset.
fn home() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
        return PathBuf::from(home);
    }
    // SAFETY: getpwuid returns a pointer into static storage or null; the
    // directory string is copied before any other call can overwrite it.
    unsafe {
        let entry = libc::getpwuid(libc::getuid());
        if !entry.is_null() && !(*entry).pw_dir.is_null() {
            let dir = std::ffi::CStr::from_ptr((*entry).pw_dir);
            return PathBuf::from(dir.to_string_lossy().into_owned());
        }
    }
    PathBuf::from("/tmp")
}

pub(crate) fn cache_root() -> PathBuf {
    if let Some(dir) = std::env::var_os("CITRUS_AGENT_CACHE").filter(|value| !value.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(dir) = std::env::var_os("XDG_CACHE_HOME").filter(|value| !value.is_empty()) {
        return PathBuf::from(dir).join("citrus/agent");
    }
    home().join(".cache/citrus/agent")
}

/// The throwaway state schema of a batch's executor.
fn batch_schema(batch: &str) -> String {
    format!("citrus_batch_{}", short_hash(batch))
}

fn short_hash(text: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(&Sha256::digest(text.as_bytes())[..8])
}

/// Join the pool and take checks until stopped (or idle for `idle_exit`).
pub fn agent(options: &AgentOptions) -> Result<i32> {
    let url = url().context("no pool: set CITRUS_POOL or ~/.config/citrus/pool")?;
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    let share = options
        .share
        .unwrap_or(cpus.saturating_sub(1))
        .clamp(1, cpus);
    let slots = options.slots.unwrap_or((share / 4).max(1)).max(1);
    let platform = docker_platform();
    let mut labels = vec![os_label().to_owned(), arch().to_owned()];
    if platform.is_some() {
        labels.push("docker".into());
    }
    labels.extend(options.labels.iter().cloned());
    labels.sort();
    labels.dedup();
    let container = match &platform {
        Some(platform) => {
            let (os, arch) = platform.split_once('/').unwrap_or(("linux", ""));
            let mut container = vec![os.to_owned(), arch.to_owned(), "docker".to_owned()];
            container.extend(options.labels.iter().cloned());
            container.sort();
            container.dedup();
            container
        }
        None => Vec::new(),
    };
    let machine = Machine {
        name: options.name.clone().unwrap_or_else(hostname),
        cpus,
        share,
        slots,
        labels,
        container,
        docker: platform.is_some(),
        native: options.native,
        cache: cache_root(),
        cargo_target_gib: options.cargo_target_gib,
        cargo_target_min_free_gib: options.cargo_target_min_free_gib,
        decline: options.decline.clone(),
    };
    std::fs::create_dir_all(&machine.cache)?;
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        libc::signal(libc::SIGTERM, on_stop as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_stop as *const () as libc::sighandler_t);
    }
    let mut client = connect(&url)?;
    client.execute(
        "insert into citrus.agents (name, labels, container, cpus, share, slots, version, state, running, seen, started, decline)
         values ($1, $2, $3, $4, $5, $6, $7, 'ready', 0, now(), now(), $8)
         on conflict (name) do update set labels = $2, container = $3, cpus = $4, share = $5,
             slots = $6, version = $7, running = 0, seen = now(), started = now(), lock_status = '',
             state = case when citrus.agents.state = 'gone' then 'ready' else citrus.agents.state end,
             decline = $8",
        &[
            &machine.name,
            &machine.labels,
            &machine.container,
            &(cpus as i32),
            &(share as i32),
            &(slots as i32),
            &VERSION,
            &machine.decline,
        ],
    )?;
    eprintln!(
        "citrus agent {}: {} of {} CPUs, {} checks at once, labels {}{} — pool {}",
        machine.name,
        share,
        cpus,
        slots,
        machine.labels.join(","),
        if machine.docker {
            format!(", containers {}", machine.container.join(","))
        } else {
            String::new()
        },
        redact(&url)
    );
    // The heartbeat keeps the agent in the pool and reads whether to drain.
    let stop = Arc::new(AtomicBool::new(false));
    // Checks a previous process of this agent claimed died with it: back in
    // the queue, or closed when their run is no longer open.
    client.execute(
        "update citrus.jobs j set state = 'done', result = 'cancelled', finished = now(),
             agent = null, claimed = null
         from citrus.runs r
         where r.id = j.run and j.agent = $1 and j.state = 'claimed' and r.state <> 'open'",
        &[&machine.name],
    )?;
    let orphans = client.execute(
        "update citrus.jobs set state = 'queued', agent = null, claimed = null
         where agent = $1 and state = 'claimed'",
        &[&machine.name],
    )?;
    // What a previous process of this agent left running (test databases,
    // executors) belongs to no batch now: it goes before any new one starts.
    remove_leftovers(&BTreeSet::new());
    if orphans > 0 {
        eprintln!(
            "citrus agent {}: {orphans} checks of a previous run of this agent back in the queue",
            machine.name
        );
        notify(&mut client, "citrus_jobs", "")?;
    }
    // A drained agent stays drained across restarts.
    let state: String = client
        .query_one(
            "select state from citrus.agents where name = $1",
            &[&machine.name],
        )?
        .get(0);
    let draining = Arc::new(AtomicBool::new(state == "draining"));
    let running = Arc::new(AtomicUsize::new(0));
    // The governor: how many CPUs the pool may use beside production right now.
    let allowed = Arc::new(AtomicUsize::new(machine.slots));
    let budget = Arc::new(AtomicUsize::new(share * 1000));
    let throttle: Arc<Mutex<&'static str>> = Arc::new(Mutex::new(""));
    let governor = if options.fixed || !cfg!(target_os = "linux") {
        None
    } else {
        let config = crate::governor::Config {
            cores: cpus as f64,
            share: share as f64,
            floor: options
                .min_cpus
                .unwrap_or((share as f64 / 4.0).max(1.0))
                .clamp(0.1, share as f64),
            target: options.target_util.unwrap_or(0.8).clamp(0.1, 1.0),
            slice: std::env::var("CITRUS_AGENT_CGROUP_PARENT")
                .ok()
                .filter(|value| !value.is_empty()),
        };
        let (stop, allowed, budget, throttle) = (
            stop.clone(),
            allowed.clone(),
            budget.clone(),
            throttle.clone(),
        );
        let (name, slots) = (machine.name.clone(), machine.slots);
        let cache = machine.cache.clone();
        let io_mib = options.io_mib.unwrap_or(200.0);
        Some(std::thread::spawn(move || {
            let mut sampler = crate::governor::Sampler::new(config.cores, config.slice.clone());
            let mut probe = crate::governor::DiskProbe::new(&cache);
            let mut write_limit = crate::governor::WriteLimit::new(&cache, io_mib);
            let mut current = config.share;
            let mut announced = current;
            let mut announced_at = Instant::now() - Duration::from_secs(60);
            let mut smoother = crate::governor::Smoother::default();
            let mut backoff = crate::governor::Backoff::new();
            while !stop.load(Ordering::SeqCst) {
                let fsync_ms = probe.as_mut().map_or(0.0, |probe| probe.tick());
                if let Some(mut sample) = sampler.sample() {
                    sample.fsync_ms = fsync_ms;
                    let sample = smoother.smooth(sample);
                    let decision = crate::governor::decide(&config, current, &sample);
                    // After a disk stall the pool does not climb back at once.
                    let holding = backoff.holding(decision.reason, Instant::now());
                    current = if holding {
                        decision.budget.min(current)
                    } else {
                        decision.budget
                    };
                    allowed.store(
                        crate::governor::allowed_slots(current, config.share, slots),
                        Ordering::SeqCst,
                    );
                    budget.store((current * 1000.0) as usize, Ordering::SeqCst);
                    *throttle.lock().unwrap() = decision.reason;
                    if let Some(dir) = config.slice.as_deref().and_then(crate::governor::slice_dir)
                    {
                        crate::governor::limit_cgroup(&dir, current);
                        if let Some(limit) = write_limit.as_mut() {
                            limit.adjust(fsync_ms, holding);
                            limit.apply(&dir);
                        }
                    }
                    if (current - announced).abs() >= 1.0
                        && announced_at.elapsed() >= Duration::from_secs(30)
                    {
                        announced_at = Instant::now();
                        eprintln!(
                            "citrus agent {name}: {current:.1} of {:.0} CPUs for the pool{}",
                            config.share,
                            if decision.reason.is_empty() {
                                String::new()
                            } else {
                                format!(" ({})", decision.reason)
                            }
                        );
                        announced = current;
                    }
                }
                let deadline = Instant::now() + Duration::from_secs(2);
                while Instant::now() < deadline && !stop.load(Ordering::SeqCst) {
                    // A sync every quarter second: stalls are short.
                    if let Some(probe) = probe.as_mut() {
                        probe.probe();
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
            if let Some(dir) = config.slice.as_deref().and_then(crate::governor::slice_dir) {
                crate::governor::limit_cgroup(&dir, config.share);
                if let Some(limit) = write_limit.as_ref() {
                    limit.lift(&dir);
                }
            }
        }))
    };
    // Caches share the disk with production: trimmed once an hour.
    let hygiene = {
        let stop = stop.clone();
        let cache = machine.cache.clone();
        let total = options.cache_gib.unwrap_or(200).max(10);
        let limits = crate::hygiene::Limits::gib((total / 3).max(5), total);
        let name = machine.name.clone();
        let machine_docker = machine.docker;
        std::thread::spawn(move || {
            let mut wait = Duration::from_secs(120);
            while !stop.load(Ordering::SeqCst) {
                let deadline = Instant::now() + wait;
                while Instant::now() < deadline && !stop.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(500));
                }
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let freed = crate::hygiene::prune(&cache, limits);
                if machine_docker {
                    crate::hygiene::docker();
                }
                if cfg!(target_os = "macos")
                    && let Err(error) = crate::worktree_cache::gc(24, 35)
                {
                    eprintln!("citrus agent {name}: host cache maintenance: {error:#}");
                }
                match crate::evidence::daily(&|| stop.load(Ordering::SeqCst)) {
                    Ok(pass) => {
                        for line in pass.failed {
                            eprintln!("citrus agent {name}: old evidence of {line}");
                        }
                        for one in pass.done {
                            eprintln!(
                                "citrus agent {name}: {} old proofs of {} moved to {}",
                                one.rows,
                                one.schema,
                                one.file.display()
                            );
                        }
                    }
                    Err(error) => eprintln!("citrus agent {name}: old evidence: {error:#}"),
                }
                if freed > (1 << 30) {
                    eprintln!("citrus agent {name}: caches trimmed by {} GiB", freed >> 30);
                }
                wait = Duration::from_secs(3600);
            }
        })
    };
    // Nobody waits for this thread: a `ps` that hangs must not hold the agent's
    // end, and it has nothing to lose.
    {
        let (stop, name) = (stop.clone(), machine.name.clone());
        std::thread::spawn(move || {
            let mut watch = crate::compile_cache::Watch::default();
            while !stop.load(Ordering::SeqCst) {
                watch.check(&name);
                let deadline = Instant::now() + crate::compile_cache::LOOK_EVERY;
                while Instant::now() < deadline && !stop.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
        });
    }
    let heartbeat = {
        let (url, name) = (url.clone(), machine.name.clone());
        let (stop, draining, running) = (stop.clone(), draining.clone(), running.clone());
        let (budget, throttle) = (budget.clone(), throttle.clone());
        std::thread::spawn(move || -> Result<()> {
            let mut client = connect(&url)?;
            while !stop.load(Ordering::SeqCst) {
                let rows = client.query(
                    "update citrus.agents set seen = now(), load = $2, running = $3,
                            budget = $4, throttle = $5, resources=$6,
                            state = case when state = 'gone' then 'ready' else state end
                     where name = $1 returning state",
                    &[
                        &name,
                        &(load_average().unwrap_or(0.0) as f32),
                        &(running.load(Ordering::SeqCst) as i32),
                        &(budget.load(Ordering::SeqCst) as f32 / 1000.0),
                        &throttle.lock().unwrap().to_string(),
                        &crate::admission::status(),
                    ],
                )?;
                let state: String = rows.first().map(|row| row.get(0)).unwrap_or_default();
                draining.store(state == "draining", Ordering::SeqCst);
                let deadline = Instant::now() + HEARTBEAT;
                while Instant::now() < deadline && !stop.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
            Ok(())
        })
    };
    let result = serve(
        &mut client,
        &url,
        &machine,
        options,
        &draining,
        &running,
        &allowed,
    );
    stop.store(true, Ordering::SeqCst);
    let _ = heartbeat.join();
    let _ = hygiene.join();
    if let Some(governor) = governor {
        let _ = governor.join();
    }
    let _ = client.execute(
        "update citrus.agents set seen = now() - interval '1 hour', running = 0 where name = $1",
        &[&machine.name],
    );
    result
}

/// Claims checks while slots are free and runs each batch on its own thread:
/// a long check holds only its own slot, and every result is reported as it
/// comes, not when the slowest check of its batch ends.
fn serve(
    client: &mut Client,
    url: &str,
    machine: &Machine,
    options: &AgentOptions,
    draining: &AtomicBool,
    running: &AtomicUsize,
    allowed: &AtomicUsize,
) -> Result<i32> {
    client.batch_execute("listen citrus_jobs")?;
    let free = Arc::new(AtomicUsize::new(machine.slots));
    let fatal: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    // Each batch: its thread, its name, whether it is the agent's own lock turn.
    let mut workers: Vec<(std::thread::JoinHandle<()>, String, bool)> = Vec::new();
    // The checks of each batch that runs.
    let mut running_checks: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut held_for_space = SpaceQueue::default();
    let mut idle_since = Instant::now();
    let mut maintained = Instant::now() - Duration::from_secs(3600);
    let mut handoff = LockHandoff::default();
    let mut handoff_batch: Option<String> = None;
    // A turn on the Mac lease for Docker work that waited behind lane holders.
    let mut mac_turn = LockHandoff::default();
    let mut mac_turn_batch: Option<String> = None;
    let mut lock_status = String::new();
    let mut disk_waiting = false;
    let mut release_seen: Option<(Instant, String)> = None;
    let mut perf_seen: Option<(Instant, String)> = None;
    let mut trimmed = Instant::now() - Duration::from_secs(3600);
    // A check that uses a lane protected by one of these locks could wait
    // for the agent itself. Older requesters can be excluded by check name.
    let mut handoff_filter = ClaimFilter {
        min_age: options.lock_wait_seconds,
        build_locks: options
            .pause_while_locked
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect(),
        decline: machine
            .decline
            .iter()
            .chain(&options.lock_handoff_decline)
            .cloned()
            .collect(),
        defer_macos: false,
        classes: None,
        quick: false,
    };
    let handoff_decline = handoff_filter.decline.clone();
    let mut normal_filter = ClaimFilter {
        decline: machine.decline.clone(),
        ..ClaimFilter::default()
    };
    // Queued work that needs the lock and waited past --lock-wait-seconds.
    let mut lock_work_filter = ClaimFilter {
        min_age: options.lock_wait_seconds,
        build_locks: handoff_filter.build_locks.clone(),
        decline: handoff_filter.decline.clone(),
        defer_macos: false,
        classes: Some(crate::sched::LOCK_CLASSES.to_vec()),
        quick: false,
    };
    // One place beside the slots for checks of a few seconds (23.12: checks of
    // one second waited three minutes at the median and 35 at p90 for a slot).
    let quick_filter = ClaimFilter {
        decline: machine.decline.clone(),
        quick: true,
        ..ClaimFilter::default()
    };
    let mut idle_cores = crate::admission::IdleCores::default();
    let mut last_claim = None::<Instant>;
    let any_filter = ClaimFilter {
        decline: machine.decline.clone(),
        ..ClaimFilter::default()
    };
    let quick_free = Arc::new(AtomicUsize::new(QUICK_CHECKS));
    let mut overload = crate::sched::Overload::default();
    let mut relief_batch: Option<String> = None;
    // Docker work that waited behind lane holders for a Mac lease turn.
    let mut docker_turn_filter = ClaimFilter {
        min_age: crate::sched::TURN_WAIT_SECONDS,
        decline: machine.decline.clone(),
        classes: Some(vec!["docker"]),
        ..ClaimFilter::default()
    };
    // Batch names must not repeat after a restart of the agent: the state schema
    // and the container of a stopped batch are still being removed while the
    // requeued checks run again under the next process.
    let process = short_hash(&format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos())
    ));
    let mut batches = 0usize;
    let result = loop {
        workers.retain(|(worker, _, _)| !worker.is_finished());
        running_checks.retain(|batch, _| workers.iter().any(|(_, name, _)| name == batch));
        running.store(
            machine.slots - free.load(Ordering::SeqCst),
            Ordering::SeqCst,
        );
        if let Some(error) = fatal.lock().unwrap().take() {
            break Err(anyhow::anyhow!(error));
        }
        if !workers.is_empty() {
            idle_since = Instant::now();
        }
        if maintained.elapsed() >= Duration::from_secs(60) {
            maintained = Instant::now();
            maintain(client, machine)?;
        }
        if STOP.load(Ordering::SeqCst) {
            eprintln!("citrus agent {}: stopped", machine.name);
            break Ok(0);
        }
        let alive_batch = |batch: &Option<String>| {
            workers
                .iter()
                .any(|(_, name, _)| Some(name) == batch.as_ref())
        };
        let no_tree = NO_TREE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let got_no_tree = |batch: &Option<String>| {
            batch.is_some() && no_tree.as_ref().map(|(_, name)| name) == batch.as_ref()
        };
        if handoff.running && !alive_batch(&handoff_batch) {
            handoff.ended(got_no_tree(&handoff_batch), Instant::now());
            handoff.running = false;
            handoff_batch = None;
            handoff.released = Some(Instant::now());
            eprintln!(
                "citrus agent {}: released the build lock after one batch",
                machine.name
            );
        }
        if mac_turn.running && !alive_batch(&mac_turn_batch) {
            mac_turn.ended(got_no_tree(&mac_turn_batch), Instant::now());
            mac_turn.running = false;
            mac_turn_batch = None;
            mac_turn.released = Some(Instant::now());
            eprintln!(
                "citrus agent {}: released the Mac lease after one Docker batch",
                machine.name
            );
        }
        // Before the drain below: a drained machine is told of as well.
        let at = crate::lanes::now();
        let long_overload = crate::admission::managed() && overload.look(load_average(), at);
        if overload.alert(long_overload, at) {
            let name = machine.name.clone();
            std::thread::spawn(move || tell_overload(&name));
        }
        // A drained agent can finish a batch but cannot use another turn.
        // Settle a finished lease above even if resume never comes.
        if draining.load(Ordering::SeqCst) {
            handoff.cancel_pending();
            mac_turn.cancel_pending();
            if !handoff.running {
                set_lock_status(client, machine, &mut lock_status, String::new())?;
            }
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }
        // Without Mac classes (any check may need the lock) the agent lets
        // the waiting lane take the lock after its own turn, as before: no
        // claims while its lock batch runs or within a second after it.
        if !crate::admission::managed()
            && (handoff.running
                || handoff
                    .released
                    .is_some_and(|at| at.elapsed() < Duration::from_secs(1)))
        {
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }
        // A batch never starts on a disk that cannot hold it: a full disk
        // fails checks with errors that look like their own (an aborted
        // transaction), so the agent waits, trims and says why instead.
        let short = disk_short(&machine.cache, disk_waiting);
        if let Some(short) = &short {
            handoff.discard_ready();
            mac_turn.discard_ready();
            if !disk_waiting {
                eprintln!(
                    "citrus agent {}: {short}; trimming caches, taking no checks",
                    machine.name
                );
                disk_waiting = true;
            }
            if workers.is_empty() {
                remove_leftovers(&BTreeSet::new());
            }
        } else if disk_waiting {
            eprintln!("citrus agent {}: disk has room again", machine.name);
            disk_waiting = false;
        }
        let mac = crate::admission::managed();
        let resource_budget = crate::resource_budget::enabled();
        // Without Mac classes any aged work may need the lock (`agent_turn`).
        lock_work_filter.classes = mac.then(|| crate::sched::LOCK_CLASSES.to_vec());
        let memory = crate::admission::sample();
        let release_waiting = if mac {
            crate::lanes::release_waiting_label(client)?
        } else {
            None
        };
        // A turn on the Xcode lock (work that needs it) or on the Mac lease
        // (Docker work) came through: one batch of that work goes first.
        let mut lease = Vec::new();
        if short.is_none()
            && let Some((path, result)) = handoff.ready()
        {
            match result
                .and_then(|file| acquire_other_locks(&options.pause_while_locked, &path, file))
            {
                Ok(files) => lease = files,
                Err(error) => eprintln!(
                    "citrus agent {}: {}: {error:#}",
                    machine.name,
                    path.display()
                ),
            }
            // Even when another agent took the work or another lock is busy,
            // yield before retrying so a waiting build can get its turn.
            if lease.is_empty() {
                handoff.released = Some(Instant::now());
            }
        }
        let mut turn_file = None;
        if short.is_none()
            && let Some((path, result)) = mac_turn.ready()
        {
            match result {
                Ok(file) => turn_file = Some(file),
                Err(error) => eprintln!(
                    "citrus agent {}: {}: {error:#}",
                    machine.name,
                    path.display()
                ),
            }
            if turn_file.is_none() {
                mac_turn.released = Some(Instant::now());
            }
        }
        // While the agent's own lock batch runs, the lock is in use by it.
        let locked = if lease.is_empty() {
            options
                .pause_while_locked
                .iter()
                .find(|path| handoff.running || held(path))
        } else {
            None
        };
        let delivery_backlog =
            cfg!(target_os = "macos") && !matches!(crate::queue::priority_backlog(true), Ok(None));
        handoff_filter.defer_macos = delivery_backlog;
        normal_filter.defer_macos = delivery_backlog;
        lock_work_filter.defer_macos = delivery_backlog;
        docker_turn_filter.defer_macos = delivery_backlog;
        let free_now = free.load(Ordering::SeqCst);
        // Checks that would write the disk under the floor are left in the queue, as if
        // declined; the others go on.
        let beside: Vec<String> = running_checks.values().flatten().cloned().collect();
        let room = if short.is_none() {
            Room::look(client, machine, &beside, &mut held_for_space)?
        } else {
            Room::default()
        };
        for (filter, base) in [
            (&mut handoff_filter, &handoff_decline),
            (&mut lock_work_filter, &handoff_decline),
            (&mut normal_filter, &machine.decline),
            (&mut docker_turn_filter, &machine.decline),
        ] {
            filter.decline = base.iter().cloned().chain(room.names()).collect();
        }
        let relief_decline = normal_filter.decline.clone();
        // The Docker executor builds its image outside the interactive shims.
        // Reserve before claiming and keep the descriptor through the batch.
        let mut mac_guard = if mac && free_now > 0 && turn_file.is_none() && short.is_none() {
            crate::lanes::mac_lease()
        } else {
            None
        };
        let grace = |released: Option<Instant>| {
            released.is_some_and(|at| at.elapsed() < Duration::from_secs(1))
        };
        let handoff_busy = handoff.pending.is_some() || handoff.running || grace(handoff.released);
        let turn_busy = mac_turn.pending.is_some() || mac_turn.running || grace(mac_turn.released);
        let aged_lock_work = locked.is_some()
            && !handoff_busy
            && short.is_none()
            && aged_work(client, machine, &lock_work_filter)?;
        let lease_holder = if mac && mac_guard.is_none() && turn_file.is_none() {
            crate::lanes::mac_lease_holder()
        } else {
            None
        };
        let aged_docker_work = mac
            && !resource_budget
            && mac_guard.is_none()
            && turn_file.is_none()
            && !turn_busy
            && short.is_none()
            && aged_work(client, machine, &docker_turn_filter)?;
        let pool_claim = mac.then(crate::lanes::mac_pool_claim).flatten();
        let exclusive_holder = (mac && pool_claim.is_none()).then(|| {
            lease_holder
                .clone()
                .unwrap_or_else(|| "Mac workspace".to_owned())
        });
        if let Some(label) = mac.then(crate::lanes::release_building).flatten() {
            release_seen = Some((Instant::now(), label));
        }
        let release_building = release_seen
            .as_ref()
            .filter(|(at, _)| at.elapsed().as_secs() < crate::sched::RELEASE_STEP_GAP_SECONDS)
            .map(|(_, label)| label.clone());
        // One look without the measurement is not its end: an older Citrus
        // build may have dropped the flag until the holder's next beat.
        if let Some(label) = crate::quiet::active()
            .map(|window| window.note(crate::lanes::now()))
            .or_else(crate::lanes::perf_holder)
        {
            perf_seen = Some((Instant::now(), label));
        }
        let perf_holder = perf_seen
            .as_ref()
            .filter(|(at, _)| at.elapsed() < Duration::from_secs(15))
            .map(|(_, label)| label.clone());
        // A check taken a moment ago still fetches its files: the cores it will
        // use look idle. A build that just took the lock starts slowly too.
        if locked.is_some() && last_claim.is_none_or(|at| at.elapsed() >= CLAIM_SETTLES) {
            idle_cores.look();
        } else {
            idle_cores = crate::admission::IdleCores::default();
        }
        let view = crate::sched::AgentView {
            release_building,
            mac,
            resource_budget,
            cpus: machine.cpus,
            slots: machine.slots,
            free: free_now,
            allowed: allowed.load(Ordering::SeqCst),
            disk_short: short.clone(),
            heavy_disk_waiting: mac && crate::lanes::heavy_disk_waiting(),
            own_disk_waiting: mac && crate::lanes::own_disk_waiting(),
            disk_free_gib: crate::disk::free_bytes(&machine.cache).map(|bytes| bytes >> 30),
            release_waiting,
            memory: memory.as_ref().map(crate::sched::Memory::of),
            lock_held: locked.map(|path| path.display().to_string()),
            pause_paths: options
                .pause_while_locked
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", "),
            lease: !lease.is_empty(),
            handoff_pending: handoff_busy,
            workers_lock_lane: workers.iter().map(|(_, _, own)| *own).collect(),
            headroom: options
                .locked_headroom
                .map(|headroom| (headroom.idle_cpus, headroom.free_gib)),
            load: load_average(),
            idle_cores: idle_cores.average(machine.cpus),
            free_memory_gib: available_memory_gib(),
            mac_lease: mac_guard.is_some() || turn_file.is_some(),
            mac_lease_holder: lease_holder,
            mac_turn_pending: turn_busy,
            aged_lock_work,
            aged_docker_work,
            perf_holder,
            exclusive_holder,
            overload_relief: long_overload && !alive_batch(&relief_batch),
        };
        let mut turn = crate::sched::agent_turn(&view);
        if room.one_at_a_time {
            turn.limit = turn.limit.min(1);
        }
        // Two builds side by side on a nearly full disk fill it, and the cap then removes
        // what the next one needs (25.12: 42 GiB removed and written again in a night).
        // A lock that came through is used all the same, or it would be asked for again and
        // again; its work then waits for the first tree like any other. So none is asked for
        // while something runs.
        let space = tree_space(&machine.cache);
        let own_turn = !lease.is_empty() || turn_file.is_some();
        let one_tree = !another_tree(space, 0);
        let now = Instant::now();
        let taken =
            !running_checks.is_empty() || no_tree_lately(no_tree.as_ref().map(|(at, _)| *at), now);
        if one_tree && taken {
            turn.queue_lock = false;
            turn.queue_mac_turn = false;
        }
        // Work that had its lock and got no tree goes before the next ordinary check: that
        // one would be in the tree again when the lock comes.
        let owed = handoff.owed(turn.queue_lock, now) || mac_turn.owed(turn.queue_mac_turn, now);
        if one_tree && (taken || owed) && turn.limit > 0 && !own_turn {
            turn.relief = None;
            let beside = if another_tree(space, crate::lanes::RELEASE) {
                turn.min_priority = turn.min_priority.max(crate::lanes::RELEASE);
                "only releases beside it"
            } else {
                turn.limit = 0;
                "nothing beside it"
            };
            turn.status = format!(
                "little free space: one build at a time until {} GiB, {beside}; {}",
                crate::sched::TWO_TREES_GIB,
                turn.status
            );
        }
        if room.drain && !own_turn {
            turn.min_priority = turn.min_priority.max(crate::lanes::RELEASE);
        }
        if let Some(why) = room.status {
            turn.status = [why, turn.status].join("; ");
            turn.status
                .truncate(turn.status.trim_end_matches("; ").len());
        }
        if turn.cancel_turns {
            handoff.cancel_pending();
            mac_turn.cancel_pending();
        }
        if turn.trim && trimmed.elapsed() >= Duration::from_secs(60) {
            trimmed = Instant::now();
            trim_caches(machine);
        }
        if turn.queue_lock
            && let Some(path) = locked
            && let Err(error) = handoff.enqueue(path)
        {
            eprintln!(
                "citrus agent {}: could not queue for {}: {error:#}",
                machine.name,
                path.display()
            );
            handoff.released = Some(Instant::now());
        }
        if turn.queue_mac_turn
            && let Err(error) = mac_turn.enqueue(&crate::lanes::root().join("mac.admission"))
        {
            eprintln!(
                "citrus agent {}: could not queue for the Mac lease: {error:#}",
                machine.name
            );
            mac_turn.released = Some(Instant::now());
        }
        let status = if !lease.is_empty() {
            format!(
                "holding {} for one batch of the work that waited for it",
                options
                    .pause_while_locked
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        } else if turn_file.is_some() {
            "holding the Mac lease for one Docker batch".to_owned()
        } else {
            turn.status.clone()
        };
        set_lock_status(client, machine, &mut lock_status, status)?;
        if short.is_some() {
            std::thread::sleep(Duration::from_secs(10));
            continue;
        }
        if !turn.keep_mac_lease {
            mac_guard = None;
        }
        let filter = if !lease.is_empty() {
            &mut handoff_filter
        } else {
            &mut normal_filter
        };
        filter.classes = if turn_file.is_some() {
            Some(vec!["docker"])
        } else {
            turn.classes.clone()
        };
        let host = (resource_budget && turn.limit > 0)
            .then(crate::resource_budget::Host::open)
            .transpose()?;
        let claimed = if turn.limit > 0 {
            if let Some(host) = &host {
                claim_budgeted(
                    client,
                    machine,
                    turn.min_priority,
                    turn.low_priority,
                    filter,
                    host,
                )?
            } else {
                claim(
                    client,
                    machine,
                    turn.limit,
                    turn.min_priority,
                    turn.low_priority,
                    filter,
                )?
                .map(|(run, checks)| (run, checks, None))
            }
        } else {
            None
        };
        // The slots took nothing: seconds of file reading need no slot. Memory,
        // a measurement window and a drain (above) still hold it.
        let claimed = match claimed {
            None if cfg!(target_os = "macos")
                && lease.is_empty()
                && turn_file.is_none()
                && view.perf_holder.is_none()
                && view.exclusive_holder.is_none()
                && quick_free.load(Ordering::SeqCst) == QUICK_CHECKS
                && (!mac || memory.as_ref().is_some_and(|m| m.blocked().is_none())) =>
            {
                let overloaded = mac && crate::sched::overloaded(view.load).is_some();
                let floor = if overloaded { crate::lanes::RELEASE } else { 0 };
                claim(client, machine, QUICK_CHECKS, floor, false, &quick_filter)?
                    .map(|(run, checks)| (run, checks, None))
            }
            claimed => claimed,
        };
        let mut relieved = false;
        let claimed = match (claimed, turn.relief) {
            (None, Some(classes)) if lease.is_empty() && turn_file.is_none() => {
                let filter = ClaimFilter {
                    decline: relief_decline,
                    classes: Some(classes),
                    ..ClaimFilter::default()
                };
                let least = crate::lanes::MERGE_QUEUE;
                let low = turn.low_priority;
                let one = if let Some(host) = &host {
                    claim_budgeted(client, machine, least, low, &filter, host)?
                } else {
                    claim(client, machine, 1, least, low, &filter)?
                        .map(|(run, checks)| (run, checks, None))
                };
                relieved = one.is_some();
                one
            }
            (claimed, _) => claimed,
        };
        let budgeted = host.is_some();
        drop(host);
        drop(pool_claim);
        if let Some((run, checks, _)) = &claimed
            && !run.quick
            && !relieved
            && let Err(error) = shadow_claim(client, machine, filter, run, checks, budgeted)
        {
            eprintln!(
                "citrus agent {}: no shadow of a claim: {error:#}",
                machine.name
            );
        }
        if let Some((run, checks, reservation)) = claimed {
            if !run.heavy_lease {
                mac_guard = None;
            }
            let free = if run.quick { &quick_free } else { &free };
            free.fetch_sub(checks.len(), Ordering::SeqCst);
            // A quick check reads files for seconds: no load to wait for.
            if !run.quick {
                last_claim = Some(Instant::now());
            }
            batches += 1;
            let batch = format!("{}-{}-{batches}", run.id, &process[..6]);
            if relieved {
                relief_batch = Some(batch.clone());
            }
            let own_lock = !lease.is_empty();
            if own_lock {
                handoff.running = true;
                handoff_batch = Some(batch.clone());
                let paths = options
                    .pause_while_locked
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                set_lock_status(
                    client,
                    machine,
                    &mut lock_status,
                    format!("holding {paths} for {} ({})", run.id, checks.join(", ")),
                )?;
            }
            if turn_file.is_some() {
                mac_turn.running = true;
                mac_turn_batch = Some(batch.clone());
            }
            ACTIVE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(batch.clone());
            let (url, machine) = (url.to_owned(), machine.clone());
            let (free, fatal) = (free.clone(), fatal.clone());
            let name = batch.clone();
            // The quick place reads files and builds nothing.
            if !run.quick {
                running_checks.insert(batch.clone(), checks.clone());
            }
            workers.push((
                std::thread::spawn(move || {
                    let result = work(&url, &machine, &run, &checks, &batch, &free, reservation);
                    drop(lease);
                    drop(turn_file);
                    drop(mac_guard);
                    ACTIVE
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .remove(&batch);
                    if let Err(error) = result {
                        *fatal.lock().unwrap() = Some(format!("{error:#}"));
                    }
                }),
                name,
                own_lock,
            ));
            idle_since = Instant::now();
            continue;
        }
        drop(mac_guard);
        if !lease.is_empty() {
            handoff.released = Some(Instant::now());
            drop(lease);
        }
        if turn_file.take().is_some() {
            mac_turn.released = Some(Instant::now());
        }
        let limit = turn.limit;
        if workers.is_empty()
            && let Some(limit) = options.idle_exit
            && idle_since.elapsed() >= Duration::from_secs(limit)
            // Work held back (memory, a lock, a measurement) is not idleness:
            // its run would wait for an agent that left.
            && !aged_work(client, machine, &any_filter)?
        {
            break Ok(0);
        }
        let _ = client
            .notifications()
            .timeout_iter(Duration::from_secs(if limit > 0 { 5 } else { 1 }))
            .next()?;
        while client.notifications().iter().next()?.is_some() {}
    };
    // STOP kills the executors; their checks go back to the queue.
    for (worker, _, _) in workers {
        let _ = worker.join();
    }
    running.store(0, Ordering::SeqCst);
    result
}

/// The busiest processes of `ps -Aceo pid=,pcpu=,comm= -r`. Names only: an
/// argument may hold a secret.
fn busiest(listing: &str) -> String {
    listing
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let (pid, cpu) = (words.next()?, words.next()?);
            let name = words.collect::<Vec<_>>().join(" ");
            (!name.is_empty()).then(|| format!("{name} (pid {pid}) {cpu}% CPU"))
        })
        .take(3)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Without `~/.config/citrus/on-overload` the agent's log has it alone.
fn tell_overload(machine: &str) {
    let listing = Command::new("/bin/ps")
        .args(["-Aceo", "pid=,pcpu=,comm=", "-r"])
        .env("LC_ALL", "C")
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default();
    let text = format!(
        "{machine}: load {:.0}, over {:.0} for 10 minutes; heavy work waits, the merge queue gets one check at a time. Busiest: {}",
        load_average().unwrap_or_default(),
        crate::sched::LOAD_LIMIT,
        busiest(&listing)
    );
    eprintln!("citrus agent {text}");
    tell_keeper("on-overload", &text);
}

/// Tell the machine's keeper: the program `~/.config/citrus/<name>` gets the text on stdin.
pub(crate) fn tell_keeper(name: &str, text: &str) {
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    let program = Path::new(&home).join(".config/citrus").join(name);
    if program.is_file()
        && let Err(error) = crate::budget::tell(
            &[program.to_string_lossy().into_owned()],
            text,
            Duration::from_secs(60),
        )
    {
        eprintln!("citrus: {}: {error:#}", program.display());
    }
}

/// One claimed batch on its own connection. Its slots come back as its
/// checks end; an error only when the pool itself cannot be reached.
fn work(
    url: &str,
    machine: &Machine,
    run: &RunRow,
    checks: &[String],
    batch: &str,
    free: &AtomicUsize,
    mut reservation: Option<crate::resource_budget::Reservation>,
) -> Result<()> {
    let mut released: Vec<String> = Vec::new();
    let outcome = (|| -> Result<()> {
        let mut client = retry_connect(url)?;
        let outcome = execute(
            &mut client,
            machine,
            run,
            checks,
            batch,
            free,
            (&mut released, reservation.as_mut()),
        );
        let _ = crate::state::Store::drop_schema(url, &batch_schema(batch));
        // A disk that filled up during the batch is the machine's failure,
        // not the checks': say so where the run's log shows it.
        if let Some(short) = disk_short(&machine.cache, false) {
            let _ = emit(
                &mut client,
                &run.id,
                &machine.name,
                &[format!(
                    "CITRUS_STAGE infrastructure failure on {}: {short} — a failure in this batch (\"No space left on device\", an aborted transaction) is the disk, not the check; the agent takes no checks until it has room",
                    machine.name
                )],
            );
        }
        let rest: Vec<String> = checks
            .iter()
            .filter(|check| !released.contains(check))
            .cloned()
            .collect();
        if let Err(error) = &outcome
            && (error.downcast_ref::<Stopped>().is_some()
                || error.downcast_ref::<crate::slots::NoSlot>().is_some())
        {
            if !run.quick && error.is::<crate::slots::NoSlot>() {
                *NO_TREE
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                    Some((Instant::now(), batch.to_owned()));
            }
            // Another agent takes them; nothing ran to completion here.
            client.execute(
                "update citrus.jobs set state = 'queued', agent = null, claimed = null
                 where run = $1 and agent = $2 and state = 'claimed' and check_name = any($3)",
                &[&run.id, &machine.name, &rest],
            )?;
            if !rest.is_empty() {
                emit(
                    &mut client,
                    &run.id,
                    &machine.name,
                    &[format!(
                        "CITRUS_STAGE {} stopped: {} back in the queue",
                        machine.name,
                        rest.join(", ")
                    )],
                )?;
            }
            notify(&mut client, "citrus_jobs", &run.id)?;
            return Ok(());
        }
        if let Err(error) = &outcome
            && let Some(hung) = error.downcast_ref::<Hung>()
        {
            // Once per run the batch goes back to the queue (a stuck
            // simulator, a lost lock); a second hung check fails honestly.
            let again: bool = client
                .query_one(
                    "select not exists (select 1 from citrus.jobs where run = $1 and hung > 0)",
                    &[&run.id],
                )?
                .get(0);
            client.execute(
                "update citrus.jobs set hung = hung + 1 where run = $1 and check_name = any($2)",
                &[&run.id, &hung.checks],
            )?;
            if again {
                client.execute(
                    "update citrus.jobs set state = 'queued', agent = null, claimed = null
                     where run = $1 and agent = $2 and state = 'claimed' and check_name = any($3)",
                    &[&run.id, &machine.name, &rest],
                )?;
                let mut lines: Vec<String> = hung
                    .lines
                    .iter()
                    .map(|line| format!("CITRUS_STAGE {line}"))
                    .collect();
                lines.push(format!(
                    "CITRUS_STAGE {} stopped them; {} back in the queue, once",
                    machine.name,
                    rest.join(", ")
                ));
                emit(&mut client, &run.id, &machine.name, &lines)?;
                notify(&mut client, "citrus_jobs", &run.id)?;
                return Ok(());
            }
            let mut lines: Vec<String> = hung
                .lines
                .iter()
                .map(|line| {
                    format!("error: {line}; it hung on its second try too, the run was stopped")
                })
                .collect();
            for check in &rest {
                lines.push(format!("CITRUS_TARGET target={check} status=FAIL exit=124"));
            }
            emit(&mut client, &run.id, &machine.name, &lines)?;
            settle(&mut client, &run.id, &rest, &BTreeMap::new())?;
            // As before: the rest of the run does not start.
            client.execute(
                "update citrus.runs set state = 'cancelled', closed = now() where id = $1 and state = 'open'",
                &[&run.id],
            )?;
            client.execute(
                "update citrus.jobs set state = 'done', result = 'cancelled', finished = now()
                 where run = $1 and state = 'queued'",
                &[&run.id],
            )?;
            notify(&mut client, "citrus_jobs", &run.id)?;
            return Ok(());
        }
        if let Err(error) = outcome {
            // The checks fail with the reason; the agent stays.
            let line = format!("citrus agent {}: {error:#}", machine.name);
            eprintln!("{line}");
            emit(&mut client, &run.id, &machine.name, &[line])?;
            for check in &rest {
                emit(
                    &mut client,
                    &run.id,
                    &machine.name,
                    &[format!("CITRUS_TARGET target={check} status=FAIL exit=125")],
                )?;
            }
            settle(&mut client, &run.id, &rest, &BTreeMap::new())?;
        }
        Ok(())
    })();
    free.fetch_add(checks.len() - released.len(), Ordering::SeqCst);
    outcome
}

fn retry_connect(url: &str) -> Result<Client> {
    let mut attempt = 0;
    loop {
        match connect(url) {
            Ok(client) => return Ok(client),
            Err(error) if attempt >= 5 => return Err(error),
            Err(_) => {
                attempt += 1;
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    }
}

/// The blocking syscall lives on its own thread so the agent still handles drain and stop.
/// Dropping the receiver leaves the thread with nowhere to send its lock, so it releases it.
#[derive(Default)]
struct LockHandoff {
    pending: Option<(PathBuf, mpsc::Receiver<std::io::Result<std::fs::File>>)>,
    running: bool,
    released: Option<Instant>,
    /// Since when its work has had the lock and no tree to build in.
    no_tree: Option<Instant>,
}

impl LockHandoff {
    /// The batch that had the lock is over.
    fn ended(&mut self, got_no_tree: bool, now: Instant) {
        let earlier = self.no_tree.filter(|since| now - *since < HELD_FOR_SPACE);
        self.no_tree = got_no_tree.then(|| earlier.unwrap_or(now));
    }

    /// Whether the tree is kept for its work while the lock is on its way: for so long at
    /// most, as whoever holds the lock may not need the tree at all.
    fn owed(&self, asks_now: bool, now: Instant) -> bool {
        (asks_now || self.pending.is_some())
            && self
                .no_tree
                .is_some_and(|since| now.saturating_duration_since(since) < HELD_FOR_SPACE)
    }

    fn enqueue(&mut self, path: &Path) -> Result<()> {
        let (send, receive) = mpsc::channel();
        let file = std::fs::File::open(path)?;
        let turn = crate::lanes::open_pool_turn(path).ok();
        std::thread::Builder::new()
            .name("pool-flock".into())
            .spawn(move || {
                // Cooperating lanes yield even if the kernel has woken this
                // waiter and hasn't scheduled it to take the build lock yet.
                if let Some(turn) = &turn {
                    let _ = flock(turn, libc::LOCK_EX);
                }
                let result = flock(&file, libc::LOCK_EX).map(|()| file);
                drop(turn);
                let _ = send.send(result);
            })?;
        self.pending = Some((path.to_owned(), receive));
        Ok(())
    }

    fn ready(&mut self) -> Option<(PathBuf, std::io::Result<std::fs::File>)> {
        let (_, receive) = self.pending.as_ref()?;
        let result = match receive.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(std::io::Error::other("lock waiter stopped"))
            }
        };
        self.pending.take().map(|(path, _)| (path, result))
    }

    fn cancel_pending(&mut self) {
        // Drop the receiver now. If the flock thread is still asleep, its
        // send will release the file immediately when the syscall returns.
        if self.pending.take().is_some() {
            self.released = Some(Instant::now());
        }
    }

    fn discard_ready(&mut self) {
        if self.ready().is_some() {
            self.released = Some(Instant::now());
        }
    }
}

fn flock(file: &std::fs::File, flags: libc::c_int) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    loop {
        // SAFETY: flock on a descriptor borrowed for this call.
        if unsafe { libc::flock(file.as_raw_fd(), flags) } == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Acquire other configured locks without waiting while holding the first lock.
fn acquire_other_locks(
    paths: &[PathBuf],
    acquired: &Path,
    file: std::fs::File,
) -> std::io::Result<Vec<std::fs::File>> {
    use std::os::unix::fs::MetadataExt;
    let mut files = vec![file];
    let mut seen = BTreeSet::new();
    let metadata = files[0].metadata()?;
    seen.insert((metadata.dev(), metadata.ino()));
    for path in paths.iter().filter(|path| *path != acquired) {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let metadata = file.metadata()?;
        if seen.insert((metadata.dev(), metadata.ino())) {
            if let Err(error) = flock(&file, libc::LOCK_EX | libc::LOCK_NB) {
                if error.kind() == std::io::ErrorKind::WouldBlock {
                    return Ok(Vec::new());
                }
                return Err(error);
            }
            files.push(file);
        }
    }
    Ok(files)
}

fn set_lock_status(
    client: &mut Client,
    machine: &Machine,
    current: &mut String,
    status: String,
) -> Result<()> {
    if *current != status {
        if !status.is_empty() {
            eprintln!("citrus agent {}: {status}", machine.name);
        }
        client.execute(
            "update citrus.agents set lock_status = $2 where name = $1",
            &[&machine.name, &status],
        )?;
        *current = status;
    }
    Ok(())
}

/// Whether another process holds a `flock` on `path` (a missing file is free).
fn held(path: &Path) -> bool {
    std::fs::File::open(path).is_ok_and(|file| flock(&file, libc::LOCK_EX | libc::LOCK_NB).is_err())
}

#[derive(Debug, Clone)]
struct RunRow {
    id: String,
    repo: String,
    commit: String,
    refname: String,
    version: String,
    profile: String,
    image: Option<crate::model::Image>,
    prepare: Vec<String>,
    priority: i32,
    low_priority: bool,
    heavy_lease: bool,
    /// Taken by the agent's quick place, outside its slots.
    quick: bool,
}

// Older requesters have no class. Keep their images and platform
// requirements subject to the same admission policy.
const JOB_CLASS: &str = "case when r.image is not null or 'docker'=any(j.requires) then 'docker'
 when j.resource_class in ('sim','swift') then j.resource_class
 when 'macos'=any(j.requires) then 'swift' else coalesce(j.resource_class,'heavy') end";

// Keep eligibility identical when looking for aged work and claiming it.
const CLAIM_FITS: &str = "((case when r.image is null then j.requires <@ $1::text[]
    else ($3 and j.requires <@ $2::text[]) or ($4 and j.requires <@ $1::text[]) end)
    and not exists (select 1 from citrus.holds h where h.until > now()
        and not ('borrowed' = any($1::text[]))
        and j.check_name like any(h.checks) and r.priority < 50
        and not (r.id like any(h.keep) or r.ref_name like any(h.keep))
        and (select count(*) from citrus.jobs b join citrus.agents a on a.name = b.agent
             where b.state = 'claimed' and b.check_name like any(h.checks)
               and not ('borrowed' = any(a.labels))) >= h.jobs))";

/// Checks one claim takes. `--jobs` of a hold counts what is claimed already, so
/// while such a hold is open every claim takes one check.
const CLAIM_LIMIT: &str = "(select case when exists (select 1 from citrus.holds h
    where h.until > now() and h.jobs > 0) then 1 else $5::bigint end)";

/// A queued check (`j` of `r`) an open hold covers. Release checks (`lanes::RELEASE`
/// and up) pass every hold.
const UNDER_HOLD: &str = "exists (select 1 from citrus.holds h where h.until > now()
    and j.check_name like any(h.checks) and r.priority < 50
    and not (r.id like any(h.keep) or r.ref_name like any(h.keep)))";

#[derive(Default)]
struct ClaimFilter {
    min_age: u32,
    build_locks: Vec<String>,
    decline: Vec<String>,
    defer_macos: bool,
    classes: Option<Vec<&'static str>>,
    /// Only checks [`QUICK_FITS`] knows to be short.
    quick: bool,
}

/// How long after a claim idle cores say nothing about the check's own use.
const CLAIM_SETTLES: Duration = Duration::from_secs(60);

/// Checks the quick place takes at once, all of one run.
const QUICK_CHECKS: usize = 4;

/// A check whose recent runs took seconds and whose longest in a month did not
/// hold a machine: it reads files and starts no build. Unknown checks are not.
const QUICK_FITS: &str = "(d.seconds <= 30 and d.longest <= 120 and r.image is null
    and not (j.requires && array['docker','macos']::text[])
    and coalesce(j.resource_class,'heavy') not in ('sim','swift'))";

fn aged_work(client: &mut Client, machine: &Machine, filter: &ClaimFilter) -> Result<bool> {
    Ok(client.query_one(
        &format!("select exists (select 1 from citrus.jobs j join citrus.runs r on r.id = j.run
          where j.state = 'queued' and r.state = 'open' and {CLAIM_FITS}
            and not (j.check_name like any($5::text[])) and r.created <= now() - make_interval(secs => $6)
            and not (r.build_locks && $7::text[])
            and (not $8 or r.priority >= 10 or not ('macos' = any(j.requires)))
            and ($9::text[] is null or ({JOB_CLASS})=any($9)))"),
        &[&machine.labels, &machine.container, &machine.docker, &(machine.native || !machine.docker), &filter.decline, &f64::from(filter.min_age), &filter.build_locks, &filter.defer_macos, &filter.classes],
    )?.get(0))
}

/// Take up to `limit` checks of the oldest run this machine can run.
fn claim(
    client: &mut Client,
    machine: &Machine,
    limit: usize,
    min_priority: i32,
    low_priority: bool,
    filter: &ClaimFilter,
) -> Result<Option<(RunRow, Vec<String>)>> {
    // Older clients submit release gates at 20. Match lane admission
    // both when filtering under pressure and when sorting the backlog.
    // Waiting work ages up to just below the merge queue (`sched::effective_priority`).
    let priority = crate::sched::effective_priority_sql();
    let query = format!(
        "with oldest as (
             select j.run from citrus.jobs j join citrus.runs r on r.id = j.run
             left join citrus.durations d on d.repo = r.repo and d.check_name = j.check_name
             where j.state = 'queued' and r.state = 'open' and ({priority}) >= $7 and {CLAIM_FITS}
               and (not $13 or {QUICK_FITS})
               and r.created <= now() - make_interval(secs => $9)
               and not (j.check_name like any($8::text[])) and not (r.build_locks && $10::text[])
               and ($12::text[] is null or ({JOB_CLASS})=any($12))
               and (not $11 or r.priority >= 10 or not ('macos' = any(j.requires)))
             order by {priority} desc, r.created limit 1),
         picked as (
             select j.run, j.check_name, ({JOB_CLASS}) as class from citrus.jobs j join citrus.runs r on r.id = j.run
             left join citrus.durations d on d.repo = r.repo and d.check_name = j.check_name
             where j.run = (select run from oldest) and j.state = 'queued' and {CLAIM_FITS}
               and (not $13 or {QUICK_FITS})
               and not (j.check_name like any($8::text[]))
               and ($12::text[] is null or ({JOB_CLASS})=any($12))
               and (not $11 or r.priority >= 10 or not ('macos' = any(j.requires)))
             order by coalesce(d.seconds, 90) desc, j.check_name limit {CLAIM_LIMIT} for update of j skip locked)
         update citrus.jobs j set state = 'claimed', agent = $6, claimed = now()
         from picked where j.run = picked.run and j.check_name = picked.check_name
         returning j.run, j.check_name,picked.class"
    );
    let native = machine.native || !machine.docker;
    let slots = limit as i64;
    let rows = retry(|| {
        client.query(
            &query,
            &[
                &machine.labels,
                &machine.container,
                &(machine.docker && !low_priority),
                &native,
                &slots,
                &machine.name,
                &min_priority,
                &filter.decline,
                &f64::from(filter.min_age),
                &filter.build_locks,
                &filter.defer_macos,
                &filter.classes,
                &filter.quick,
            ],
        )
    })?;
    let Some(first) = rows.first() else {
        return Ok(None);
    };
    let id: String = first.get(0);
    let mut checks: Vec<String> = rows.iter().map(|row| row.get(1)).collect();
    checks.sort();
    let row = client.query_one(
        "select id, repo, commit_sha, ref_name, version, profile, image, prepare, priority from citrus.runs where id = $1",
        &[&id],
    )?;
    let image: Option<serde_json::Value> = row.get(6);
    let run = RunRow {
        id: row.get(0),
        repo: row.get(1),
        commit: row.get(2),
        refname: row.get(3),
        version: row.get(4),
        profile: row.get(5),
        image: image.map(serde_json::from_value).transpose()?,
        prepare: row.get(7),
        priority: row.get(8),
        low_priority,
        quick: filter.quick,
        heavy_lease: rows.iter().any(|row| row.get::<_, String>(2) == "docker"),
    };
    Ok(Some((run, checks)))
}

// A native candidate with ordinary tools gives a ready MacBook poll cycle
// first. This grace is measured from the job's creation, so a busy or
// budget-limited MacBook cannot keep compatible work indefinitely.
const PREFERRED_MAC: &str =
    "(not $14 or coalesce(j.budget_class,j.resource_class,'heavy') not in ('tiny','light','cargo')
    or 'docker'=any(j.requires)
    or r.created <= now() - interval '20 seconds'
    or not exists (select 1 from citrus.agents a where a.name = 'macbook'
        and a.state = 'ready' and a.running < a.slots
        and a.seen > now() - interval '30 seconds'
        and j.requires <@ a.labels
        and not (j.check_name like any(a.decline))))";

type Claim = (
    RunRow,
    Vec<String>,
    Option<crate::resource_budget::Reservation>,
);

/// Mac claims reserve one check at a time, before publishing the claim.
fn claim_budgeted(
    client: &mut Client,
    machine: &Machine,
    min_priority: i32,
    low_priority: bool,
    filter: &ClaimFilter,
    host: &crate::resource_budget::Host,
) -> Result<Option<Claim>> {
    let priority = crate::sched::effective_priority_sql();
    let native = machine.native || !machine.docker;
    let docker = machine.docker && !low_priority;
    let slots = 1i64;
    let prefer = machine.name == "machome";
    let class = {
        // An image running natively does not start the Docker VM. Keep
        // explicit Docker requirements and actual container execution heavy.
        "case when 'docker'=any(j.requires) or (r.image is not null and $3 and j.requires <@ $2::text[]) then 'docker'
            when j.resource_class in ('sim','swift') then j.resource_class
            when j.budget_class is not null then j.budget_class
            when 'macos'=any(j.requires) then 'swift'
            else coalesce(j.resource_class,'heavy') end"
    };
    let preferred = PREFERRED_MAC;
    let profiles = {
        let defaults: serde_json::Map<String, serde_json::Value> = crate::resource_budget::CLASSES
            .iter()
            .map(|class| {
                (
                    (*class).to_owned(),
                    serde_json::json!(crate::resource_budget::default_profile(class, host.cpus)),
                )
            })
            .collect();
        let peaks: serde_json::Map<String, serde_json::Value> =
            crate::resource_budget::Profiles::load()
                .iter()
                .filter_map(|(key, peak)| {
                    let (_, class) = key.rsplit_once('\u{1f}')?;
                    Some((
                        key.to_owned(),
                        serde_json::json!(crate::resource_budget::estimate(
                            Some(peak),
                            class,
                            host.cpus
                        )),
                    ))
                })
                .collect();
        serde_json::json!({"default": defaults, "peaks": peaks, "rss_mib": host.budget.ram_mib,
            "cores": host.budget.cores, "cpus": host.cpus})
    };
    let query = format!(
        "with eligible as not materialized (
             select j.run, j.check_name, r.created, ({priority}) as priority, ({class}) as class,
                 (p.profile->>'rss_mib')::bigint as rss_mib,
                 case when j.resource_jobs > 0 and ({class}) <> 'docker'
                     then least(greatest(j.resource_jobs, (observed->>'cores')::int), (($13::jsonb)->>'cpus')::int)
                     else (p.profile->>'cores')::int end as cores
             from citrus.jobs j join citrus.runs r on r.id = j.run
             cross join lateral (select ($13::jsonb)->'peaks'->(encode(sha256(convert_to(r.repo, 'UTF8')), 'hex') || chr(31) || 'pool' || chr(31)
                 || j.check_name || chr(31) || ({class})) as observed) h
             cross join lateral (select coalesce(observed, ($13::jsonb)->'default'->({class})) as profile) p
             where j.state = 'queued' and r.state = 'open' and ({priority}) >= $7 and {CLAIM_FITS}
               and r.created <= now() - make_interval(secs => $9)
               and not (j.check_name like any($8::text[])) and not (r.build_locks && $10::text[])
               and ($12::text[] is null or ({class})=any($12))
               and (not $11 or r.priority >= 10 or not ('macos' = any(j.requires)))
               and {preferred}),
         fitting as not materialized (
             select * from eligible where $13::jsonb is null
                 or rss_mib <= (($13::jsonb)->>'rss_mib')::bigint and cores <= (($13::jsonb)->>'cores')::int),
         oldest as (
             select run from fitting order by priority desc, created limit 1),
         picked as (
             select f.* from fitting f join citrus.jobs j using (run, check_name)
             join citrus.runs r on r.id = f.run
             left join citrus.durations d on d.repo = r.repo and d.check_name = f.check_name
             where f.run = (select run from oldest) and j.state = 'queued'
             order by coalesce(d.seconds, 90) desc, f.check_name limit $5 for update of j skip locked)
         update citrus.jobs j set state = 'claimed', agent = $6, claimed = now()
         from picked where j.run = picked.run and j.check_name = picked.check_name
         returning j.run, j.check_name, picked.class, picked.rss_mib, picked.cores,
                   extract(epoch from now() - picked.created)::double precision"
    );
    let mut tx = client.transaction()?;
    let rows = tx.query(
        &query,
        &[
            &machine.labels,
            &machine.container,
            &docker,
            &native,
            &slots,
            &machine.name,
            &min_priority,
            &filter.decline,
            &f64::from(filter.min_age),
            &filter.build_locks,
            &filter.defer_macos,
            &filter.classes,
            &profiles,
            &prefer,
        ],
    )?;
    let Some(first) = rows.first() else {
        return Ok(None);
    };
    let id: String = first.get(0);
    let mut checks: Vec<String> = rows.iter().map(|row| row.get(1)).collect();
    checks.sort();
    let row = tx.query_one(
        "select id, repo, commit_sha, ref_name, version, profile, image, prepare, priority from citrus.runs where id = $1",
        &[&id],
    )?;
    let image: Option<serde_json::Value> = row.get(6);
    let class: String = first.get(2);
    let run = RunRow {
        id: row.get(0),
        repo: row.get(1),
        commit: row.get(2),
        refname: row.get(3),
        version: row.get(4),
        profile: row.get(5),
        image: image.map(serde_json::from_value).transpose()?,
        prepare: row.get(7),
        priority: row.get(8),
        low_priority,
        quick: false,
        heavy_lease: crate::resource_budget::heavy(&class),
    };
    let mut reservation = host.reserve(crate::resource_budget::Profile {
        rss_mib: first.get::<_, i64>(3) as u64,
        cores: first.get::<_, i32>(4) as usize,
    })?;
    reservation.check = Some(crate::resource_budget::Check {
        key: crate::resource_budget::key(&run.repo, "pool", &checks[0], &class),
        wait: first.get(5),
        label: checks[0].clone(),
    });
    tx.commit()?;
    Ok(Some((run, checks, Some(reservation))))
}

/// Shadow of the kernel's claim rule: which run it takes a check of, among what
/// was queued with the claimed ones. The facts (labels, holds, admission) are
/// read by the claim's own condition; the order and the machine's state are the
/// kernel's.
fn shadow_claim(
    client: &mut Client,
    machine: &Machine,
    filter: &ClaimFilter,
    run: &RunRow,
    checks: &[String],
    budgeted: bool,
) -> Result<()> {
    let rows = client.query(
        &format!(
            "select j.run, j.check_name, ({JOB_CLASS}), r.priority,
                    (extract(epoch from now() - r.created) * 1000)::bigint,
                    {CLAIM_FITS} or j.run = $5,
                    r.build_locks && $6::text[], 'macos' = any(j.requires)
             from citrus.jobs j join citrus.runs r on r.id = j.run
             where r.state = 'open' and (j.state = 'queued' or (j.run = $5 and j.check_name = any($7)))
             order by r.created limit 500"
        ),
        &[
            &machine.labels,
            &machine.container,
            &(machine.docker && !run.low_priority),
            &(machine.native || !machine.docker),
            &run.id,
            &filter.build_locks,
            &checks,
        ],
    )?;
    let queued: Vec<crate::kernel::asks::QueuedCheck> = rows
        .iter()
        .map(|row| {
            let (check, class): (String, String) = (row.get(1), row.get(2));
            let (priority, waited): (i32, i64) = (row.get(3), row.get(4));
            let (fits, locked, macos): (bool, Option<bool>, bool) =
                (row.get(5), row.get(6), row.get(7));
            let declined = filter
                .decline
                .iter()
                .any(|pattern| like_match(pattern, &check));
            let blocked = if !fits {
                Some("labels or a hold")
            } else if declined {
                Some("no admission")
            } else if locked == Some(true) {
                Some("its build lock is taken")
            } else if filter.defer_macos && macos && priority < 10 {
                Some("macOS work is deferred")
            } else if waited < i64::from(filter.min_age) * 1000 {
                Some("left to another machine first")
            } else if filter
                .classes
                .as_ref()
                .is_some_and(|classes| !classes.contains(&class.as_str()))
            {
                Some("another class has the turn")
            } else {
                None
            };
            crate::kernel::asks::QueuedCheck {
                run: row.get(0),
                check,
                class,
                priority,
                waited,
                blocked: blocked.map(str::to_owned),
            }
        })
        .collect();
    let here = crate::kernel::asks::bare_machine(&machine.name);
    let Some(kernel) = crate::shadow::guarded(|| crate::kernel::asks::claim(&here, &queued)) else {
        return Ok(());
    };
    let ahead: Vec<_> = queued
        .iter()
        .filter(|check| Some(&check.run) == kernel.as_ref() || check.run == run.id)
        .take(12)
        .map(|check| {
            serde_json::json!({
                "run": check.run, "check": check.check, "class": check.class,
                "priority": check.priority, "waited_s": check.waited / 1000,
                "blocked": check.blocked,
            })
        })
        .collect();
    crate::shadow::record(
        "claim",
        &serde_json::json!(run.id),
        &serde_json::json!(kernel),
        None,
        serde_json::json!({
            "machine": machine.name, "budgeted": budgeted,
            "queued": queued.len(), "checks": ahead,
        }),
    );
    Ok(())
}

fn emit(client: &mut Client, run: &str, agent: &str, lines: &[String]) -> Result<()> {
    if lines.is_empty() {
        return Ok(());
    }
    retry(|| {
        let mut tx = client.transaction()?;
        let statement =
            tx.prepare("insert into citrus.events (run, agent, line) values ($1, $2, $3)")?;
        for line in lines {
            tx.execute(&statement, &[&run, &agent, line])?;
        }
        tx.execute("select pg_notify('citrus_events', $1)", &[&run])?;
        tx.commit()
    })
}

/// Results of a batch: reported ones as reported, the rest failed.
fn settle(
    client: &mut Client,
    run: &str,
    checks: &[String],
    reported: &BTreeMap<String, (String, Option<f32>)>,
) -> Result<()> {
    for check in checks {
        let (result, seconds) = match reported.get(check) {
            Some((status, seconds)) if status == "PASS" => ("passed", *seconds),
            Some((_, seconds)) => ("failed", *seconds),
            None => ("failed", None),
        };
        retry(|| {
            client.execute(
                // Not over a check its run dropped meanwhile (`Lost`).
                "update citrus.jobs set state = 'done', result = $3, seconds = $4, finished = now()
                 where run = $1 and check_name = $2 and state <> 'done'",
                &[&run, check, &result, &seconds],
            )
        })?;
        // A passed check's time moves its smoothed duration (a failure often
        // stops early and says nothing about how long the check takes).
        if let ("passed", Some(seconds)) = (result, seconds) {
            // The longest pass stays for 30 days, then the next pass replaces it.
            let _ = client.execute(
                "insert into citrus.durations (repo, check_name, seconds, longest, longest_at)
                 select r.repo, $2, $3, $3, now() from citrus.runs r where r.id = $1
                 on conflict (repo, check_name)
                 do update set seconds = citrus.durations.seconds * 0.7 + excluded.seconds * 0.3,
                     longest = case when excluded.seconds >= citrus.durations.longest
                         or citrus.durations.longest_at is null
                         or citrus.durations.longest_at < now() - interval '30 days'
                         then excluded.seconds else citrus.durations.longest end,
                     longest_at = case when excluded.seconds >= citrus.durations.longest
                         or citrus.durations.longest_at is null
                         or citrus.durations.longest_at < now() - interval '30 days'
                         then now() else citrus.durations.longest_at end",
                &[&run, check, &seconds],
            );
        }
    }
    client.execute("select pg_notify('citrus_events', $1)", &[&run])?;
    Ok(())
}

fn git_at(dir: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("git {}", args.join(" ")))?;
    if !output.status.success() {
        bail!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// The run's commit in the tree of a slot: a worktree of a cached mirror of the
/// repository, at a path that never changes (see `slots`).
fn checkout(
    machine: &Machine,
    run: &RunRow,
    slot: &crate::slots::Slot,
) -> Result<(PathBuf, PathBuf)> {
    // Batches of one agent share the mirror: one fetch or worktree at a time.
    static MIRRORS: Mutex<()> = Mutex::new(());
    let _guard = MIRRORS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mirror = machine
        .cache
        .join("repos")
        .join(format!("{}.git", short_hash(&run.repo)));
    if !mirror.join("HEAD").exists() {
        std::fs::create_dir_all(&mirror)?;
        git_at(&mirror, &["init", "--bare", "-q"])?;
    }
    let commit = format!("{}^{{commit}}", run.commit);
    if git_at(&mirror, &["cat-file", "-e", &commit]).is_err() {
        let spec = format!("+{}:{}", run.refname, run.refname);
        git_at(&mirror, &["fetch", "-q", "--no-tags", &run.repo, &spec])?;
    }
    let tree = slot.tree();
    checkout_tree(&mirror, &tree, &run.commit)?;
    let files = machine_files(&run.repo);
    overlay(&files, &tree)?;
    exclude_overlaid(&files, &tree)?;
    Ok((mirror, tree))
}

/// The caller holds the slot's lock throughout checkout and execution.
fn checkout_tree(mirror: &Path, tree: &Path, commit: &str) -> Result<()> {
    match std::fs::symlink_metadata(tree) {
        Ok(metadata) if metadata.is_dir() => {
            // Keep unchanged files and their timestamps in a healthy checkout.
            let refreshed = (|| -> Result<()> {
                let common = git_at(
                    tree,
                    &["rev-parse", "--path-format=absolute", "--git-common-dir"],
                )?;
                if Path::new(&common).canonicalize()? != mirror.canonicalize()? {
                    bail!("the checkout belongs to another repository");
                }
                git_at(tree, &["checkout", "-q", "--force", "--detach", commit])?;
                git_at(tree, &["clean", "-ffdxq"])?;
                Ok(())
            })();
            match refreshed {
                Ok(()) => return Ok(()),
                Err(error) => eprintln!(
                    "citrus agent: rebuilding slot tree {}: {error:#}",
                    tree.display()
                ),
            }
            std::fs::remove_dir_all(tree)
                .with_context(|| format!("remove damaged slot tree {}", tree.display()))?;
        }
        Ok(_) => std::fs::remove_file(tree)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    std::fs::create_dir_all(tree.parent().context("slot dir")?)?;
    // --force reuses this missing worktree registration without pruning other slots.
    git_at(
        mirror,
        &[
            "worktree",
            "add",
            "-q",
            "--force",
            "--detach",
            &tree.to_string_lossy(),
            commit,
        ],
    )?;
    Ok(())
}

/// Run an iOS command from a fixed native pool checkout on this Mac.
pub fn local_ios(slots: usize, argv: &[std::ffi::OsString]) -> Result<i32> {
    use std::os::unix::process::ExitStatusExt;
    let (program, args) = argv.split_first().context("missing iOS build command")?;
    let repo = crate::repo::Repo::discover()?;
    if std::env::var_os(crate::slots::ENV_TREE).is_some_and(|tree| Path::new(&tree) == repo.root) {
        let status = Command::new(program).args(args).status()?;
        return Ok(status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)));
    }
    let remote = std::env::var("CITRUS_POOL_REMOTE")
        .ok()
        .filter(|remote| !remote.is_empty())
        .unwrap_or_else(|| "origin".into());
    let url = repo.git(&["remote", "get-url", &remote])?;
    let cache = cache_root();
    let key = short_hash(&url);
    let slots = if another_tree(tree_space(&cache), crate::lanes::inherited_priority()) {
        slots
    } else {
        1
    };
    let in_lane = std::env::var_os("CITRUS_LANE").is_some_and(|lanes| !lanes.is_empty());
    let trees = cache.join("slots").join(&key);
    let slot = crate::slots::claim_by_hand(&trees, slots, "local-ios", in_lane)?;
    slot.name_holder("local-ios");
    let mirror = cache.join("repos").join(format!("{key}.git"));
    std::fs::create_dir_all(&mirror)?;
    if !mirror.join("HEAD").exists() {
        git_at(&mirror, &["init", "--bare", "-q"])?;
    }
    if git_at(&mirror, &["remote", "get-url", "origin"]).is_err() {
        let origin = repo.git(&["remote", "get-url", "origin"])?;
        git_at(&mirror, &["config", "remote.origin.url", &origin])?;
    }
    let head = repo.git(&["rev-parse", "HEAD"])?;
    let snapshot = repo.snapshot()?;
    let committed = repo.git(&["rev-parse", "HEAD^{tree}"])?;
    let reference = format!("refs/citrus/local-slot/{}", crate::exec::unique());
    let object = if snapshot == committed {
        head.clone()
    } else {
        let output = crate::repo::git()
            .current_dir(&repo.root)
            .args([
                "-c",
                "user.name=Citrus",
                "-c",
                "user.email=citrus@invalid",
                "commit-tree",
                &snapshot,
                "-p",
                &head,
                "-m",
                "Local Citrus slot snapshot",
            ])
            .output()?;
        if !output.status.success() {
            bail!("cannot create the local slot snapshot");
        }
        String::from_utf8(output.stdout)?.trim().to_owned()
    };
    repo.git(&["update-ref", &reference, &object])?;
    let source = repo.root.to_str().context("checkout path is not UTF-8")?;
    let fetched = git_at(
        &mirror,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            source,
            &reference,
        ],
    );
    let released = repo.git(&["update-ref", "-d", &reference, &object]);
    fetched?;
    released?;
    let tree = slot.tree();
    checkout_tree(&mirror, &tree, &head)?;
    if snapshot != committed {
        git_at(&tree, &["read-tree", "--reset", "-u", &snapshot])?;
        git_at(&tree, &["reset", "--mixed", "--quiet", &head])?;
    }
    let files = machine_files(&url);
    overlay(&files, &tree)?;
    exclude_overlaid(&files, &tree)?;
    let own = slot.dir().join("own");
    let guard = crate::slots::Guard::new(&tree, &head, Some(&own));
    guard.record();
    let status = Command::new(program)
        .args(args)
        .current_dir(&tree)
        .env(crate::slots::ENV_TREE, &tree)
        .env(crate::slots::ENV_COMMIT, &head)
        .env(crate::slots::ENV_OWN, &own)
        .env("CITRUS_IOS_SOURCE", &repo.root)
        .status()?;
    Ok(status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)))
}

/// Files this machine adds to every tree of a repository (`#![private]`
/// paths such as local test credentials): `CITRUS_AGENT_FILES/<repo>/…`,
/// by default `~/.config/citrus/files/<repo>/…`, where <repo> is the last
/// segment of the remote URL without `.git`.
fn machine_files(repo: &str) -> PathBuf {
    let name = repo
        .trim_end_matches('/')
        .rsplit(['/', ':'])
        .next()
        .unwrap_or(repo)
        .trim_end_matches(".git")
        .to_owned();
    let root = std::env::var_os("CITRUS_AGENT_FILES")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config/citrus/files"));
    root.join(name)
}

fn overlay(from: &Path, to: &Path) -> Result<()> {
    let Ok(entries) = std::fs::read_dir(from) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let source = entry.path();
        let target = to.join(entry.file_name());
        if source.is_dir() {
            std::fs::create_dir_all(&target)?;
            overlay(&source, &target)?;
        } else {
            std::fs::copy(&source, &target)
                .with_context(|| format!("copy {} into the tree", source.display()))?;
        }
    }
    Ok(())
}

const OVERLAY_BEGIN: &str = "# citrus: machine files (overlaid by the pool, not inputs)";
const OVERLAY_END: &str = "# citrus: end of machine files";

/// The machine files are not the run's inputs: untracked in the tree, they would join the files a
/// declared target reads (`git ls-files --others --exclude-standard`), and its fingerprint after the
/// run would differ from the one planned in the submitter's checkout, so no receipt is written.
/// They go into the tree's `info/exclude` (shared by the mirror's worktrees, which all get the same
/// files) as one block that is replaced on every checkout. A tracked file the machine overrides
/// stays listed: excludes never hide tracked files.
fn exclude_overlaid(from: &Path, tree: &Path) -> Result<()> {
    let mut paths = Vec::new();
    collect_files(from, Path::new(""), &mut paths);
    paths.sort();
    let exclude = git_at(tree, &["rev-parse", "--git-path", "info/exclude"])?;
    let exclude = tree.join(exclude);
    let current = std::fs::read_to_string(&exclude).unwrap_or_default();
    let mut kept = Vec::new();
    let mut inside = false;
    for line in current.lines() {
        if line == OVERLAY_BEGIN {
            inside = true;
        } else if line == OVERLAY_END {
            inside = false;
        } else if !inside {
            kept.push(line.to_owned());
        }
    }
    if !paths.is_empty() {
        kept.push(OVERLAY_BEGIN.to_owned());
        kept.extend(paths.iter().map(|path| format!("/{}", ignore_escape(path))));
        kept.push(OVERLAY_END.to_owned());
    }
    let mut text = kept.join("\n");
    if !text.is_empty() {
        text.push('\n');
    }
    if text != current {
        if let Some(dir) = exclude.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&exclude, text).with_context(|| format!("write {}", exclude.display()))?;
    }
    Ok(())
}

fn collect_files(dir: &Path, prefix: &Path, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let source = entry.path();
        let relative = prefix.join(entry.file_name());
        if source.is_dir() {
            collect_files(&source, &relative, out);
        } else {
            out.push(relative.to_string_lossy().into_owned());
        }
    }
}

/// A path as a literal gitignore pattern.
fn ignore_escape(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        if matches!(c, '\\' | '*' | '?' | '[' | '!' | '#') {
            out.push('\\');
        }
        out.push(c);
    }
    if out.ends_with(' ') {
        out.insert(out.len() - 1, '\\');
    }
    out
}

/// The environment of a containerized executor, in a file only the agent can
/// read: `docker run -e KEY=VALUE` would put the pool's database URL, password
/// and all, into the Docker client's argv, which every user of the machine
/// sees in `ps` and /proc. The client reads the file before it creates the
/// container (`--cidfile` says when that happened); the file goes then, or
/// when this is dropped, whichever comes first.
struct EnvFile {
    path: PathBuf,
    cidfile: PathBuf,
}

impl EnvFile {
    /// Writes `env` to `<dir>/<name>.env` (0600, in a 0700 directory) and
    /// points `command` (a `docker run`) at it.
    fn pass(
        command: &mut Command,
        dir: &Path,
        name: &str,
        env: &[(String, String)],
    ) -> Result<EnvFile> {
        use std::io::Write as _;
        use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("create {}", dir.display()))?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        let mut text = String::new();
        for (key, value) in env {
            if key.contains(['=', '\n']) || value.contains('\n') {
                bail!("{key} cannot be passed in an env file");
            }
            text.push_str(&format!("{key}={value}\n"));
        }
        let envfile = EnvFile {
            path: dir.join(format!("{name}.env")),
            cidfile: dir.join(format!("{name}.cid")),
        };
        // What a killed agent left under this name.
        let _ = std::fs::remove_file(&envfile.path);
        let _ = std::fs::remove_file(&envfile.cidfile);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&envfile.path)
            .with_context(|| format!("create {}", envfile.path.display()))?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        command
            .arg("--env-file")
            .arg(&envfile.path)
            .arg("--cidfile")
            .arg(&envfile.cidfile);
        Ok(envfile)
    }

    /// Whether the container exists: the client has read the file.
    fn read(&self) -> bool {
        std::fs::metadata(&self.cidfile).is_ok_and(|meta| meta.len() > 0)
    }
}

impl Drop for EnvFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(&self.cidfile);
    }
}

/// A batch's executor. Until it is dropped nothing of the batch may run any
/// more: dropping it (an error of the agent half way, a panic) stops the
/// executor, its container and the containers its checks started, and waits
/// for them, so the slot the batch holds is free only when nothing uses it.
struct Executor {
    child: std::process::Child,
    /// The executor's container (`docker run --name`), when it runs in one.
    container: Option<String>,
    batch: String,
    /// The executor ended by itself and was waited for.
    ended: bool,
    /// A native executor's `citrus run --local` starts its worker in a session
    /// of its own, which outlives the executor: how to cancel that run
    /// (`citrus cancel <run>` in the tree, with the executor's state), once
    /// its id is known.
    local: Option<LocalRun>,
}

struct LocalRun {
    exe: PathBuf,
    tree: PathBuf,
    env: Vec<(String, String)>,
    id: Option<String>,
}

/// The local run a native executor started: its first line names it
/// (`citrus: <run> local — …`).
fn local_run_id(line: &str) -> Option<String> {
    let rest = line.strip_prefix("citrus: ")?;
    let mut words = rest.split_whitespace();
    let id = words.next()?;
    (id.starts_with("r-") && words.next() == Some("local")).then(|| id.to_owned())
}

impl Executor {
    fn wait(&mut self) -> Result<std::process::ExitStatus> {
        let status = self.child.wait()?;
        self.ended = true;
        Ok(status)
    }

    /// Stops the container (the Docker client then ends) and the executor.
    /// A native executor's local run is cancelled first: its worker, the
    /// checks it runs and the lanes they hold end with it (killing only the
    /// executor left a cold build holding the Mac's Xcode lane for an hour).
    fn kill(&mut self) {
        if let Some(LocalRun {
            exe,
            tree,
            env,
            id: Some(id),
        }) = self.local.take()
        {
            let _ = Command::new(&exe)
                .args(["cancel", &id])
                .current_dir(&tree)
                .envs(env)
                .env_remove("CITRUS_POOL")
                .env_remove("CITRUS_PROTOCOL")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        if let Some(name) = &self.container {
            let _ = Command::new("docker")
                .args(["kill", name])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = self.child.kill();
    }
}

impl Drop for Executor {
    fn drop(&mut self) {
        if !self.ended {
            self.kill();
            let _ = self.child.wait();
            // `docker kill` only signals; `rm -f` returns once it is gone.
            if let Some(name) = &self.container {
                let _ = Command::new("docker")
                    .args(["rm", "-f", name])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
        // Test stacks of the batch mount its tree: they go before the slot.
        remove_batch(&self.batch);
    }
}

/// Lets the child keep `fd` open across exec (Rust opens everything
/// `O_CLOEXEC`). Only the child's copy changes.
fn inherit_fd(command: &mut Command, fd: std::os::fd::RawFd) {
    use std::os::unix::process::CommandExt as _;
    // SAFETY: fcntl is async-signal-safe; it runs in the forked child on a
    // descriptor the parent keeps open until the child has started.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

fn shell_quote(word: &str) -> String {
    if !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:,@%+".contains(c))
    {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

/// The executor's argv, after the run's `#![prepare]` command when it has one.
fn with_prepare(prepare: &[String], exe: &str, args: &[String]) -> Vec<String> {
    let mut argv = Vec::new();
    if !prepare.is_empty() {
        // `citrus …` in the command is this run's own executor.
        let script = prepare
            .iter()
            .enumerate()
            .map(|(at, word)| {
                if at == 0 && word == "citrus" {
                    shell_quote(exe)
                } else {
                    shell_quote(word)
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        argv.extend([
            "sh".to_owned(),
            "-c".to_owned(),
            format!("{script} && exec \"$@\""),
            "citrus-prepare".to_owned(),
        ]);
    }
    argv.push(exe.to_owned());
    argv.extend(args.iter().cloned());
    argv
}

/// Citrus builds of other versions no run used for this long go.
const BINARY_IDLE: Duration = Duration::from_secs(7 * 24 * 3600);
/// The most recently used versions stay whatever their age.
const BINARIES_KEPT: usize = 2;

/// Marks a version as used now: `prune_binaries` goes by this time.
fn touch_binary(version_dir: &Path) {
    if let Ok(dir) = std::fs::File::open(version_dir) {
        let _ = dir.set_modified(std::time::SystemTime::now());
    }
}

/// Removes the Citrus versions under `bin` idle for `idle`, except the
/// `BINARIES_KEPT` used last and those in `needed`; returns the removed ones.
/// A version needed again comes back from the pool or is built once more.
fn prune_binaries(bin: &Path, needed: &BTreeSet<String>, idle: Duration) -> Vec<String> {
    let mut versions: Vec<(std::time::SystemTime, String)> = std::fs::read_dir(bin)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            // Locks and builds in progress start with a dot.
            (!name.starts_with('.')).then_some(())?;
            Some((entry.metadata().ok()?.modified().ok()?, name))
        })
        .collect();
    versions.sort_by(|a, b| b.cmp(a));
    versions
        .into_iter()
        .skip(BINARIES_KEPT)
        .filter(|(used, name)| {
            !needed.contains(name) && used.elapsed().is_ok_and(|elapsed| elapsed > idle)
        })
        .filter_map(|(_, name)| {
            std::fs::remove_dir_all(bin.join(&name))
                .is_ok()
                .then_some(name)
        })
        .collect()
}

/// A Citrus binary of `version` for this machine, or (`linux`) for its containers.
fn executor(
    machine: &Machine,
    version: &str,
    container: Option<&str>,
    announce: &mut dyn FnMut(String) -> Result<()>,
) -> Result<PathBuf> {
    let own = std::env::current_exe()?;
    let same_platform =
        container.is_none_or(|platform| platform == format!("{}/{}", os_label(), arch()));
    if std::env::var("CITRUS_POOL_EXECUTOR").as_deref() == Ok("self") {
        if !same_platform {
            bail!(
                "CITRUS_POOL_EXECUTOR=self cannot run in a {} container",
                container.unwrap_or("")
            );
        }
        return Ok(own);
    }
    if version == VERSION && same_platform {
        return Ok(own);
    }
    if version == "unknown" || version.ends_with("-dirty") || version.len() < 7 {
        bail!("the run's Citrus build {version} is not a commit");
    }
    let platform = container
        .map(|platform| platform.replace('/', "-"))
        .unwrap_or_else(|| format!("{}-{}", os_label(), arch()));
    let dir = machine.cache.join("bin").join(version).join(&platform);
    let binary = dir.join("bin/citrus");
    if binary.exists() {
        touch_binary(&machine.cache.join("bin").join(version));
        return Ok(binary);
    }
    if let Some(url) = url()
        && let Ok(mut client) = connect(&url)
        && fetch_binary(&mut client, version, &platform, &binary)?
    {
        announce(format!(
            "takes Citrus {} for {platform} from the pool",
            &version[..12.min(version.len())]
        ))?;
        return Ok(binary);
    }
    // Batches of one agent build one version one at a time: they share the
    // process id the staging directory is named by (three at once raced on
    // its files and all failed, 2026-11-16). The next one takes the build.
    std::fs::create_dir_all(machine.cache.join("bin"))?;
    let turn = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(
            machine
                .cache
                .join("bin")
                .join(format!(".{version}-{platform}.lock")),
        )?;
    {
        use std::os::fd::AsRawFd;
        // SAFETY: flock on a descriptor this function owns, held until it returns.
        unsafe { libc::flock(turn.as_raw_fd(), libc::LOCK_EX) };
    }
    if binary.exists() {
        return Ok(binary);
    }
    let staging = machine
        .cache
        .join("bin")
        .join(format!(".{version}-{platform}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging)?;
    announce(format!(
        "builds Citrus {} for {platform} (once per version)",
        &version[..12.min(version.len())]
    ))?;
    // Incremental: one target directory per machine (or Docker volume) kept
    // between versions, profile `fast`; the next commit rebuilds in seconds.
    let status = match container {
        None => Command::new("cargo")
            .args(["install", "--quiet", "--locked", "--git", REPOSITORY])
            .args(["--rev", version, "--profile", "fast", "--root"])
            .arg(&staging)
            .env("CITRUS_BUILD_COMMIT", version)
            .env("CARGO_TARGET_DIR", machine.cache.join("citrus-target"))
            .stdin(Stdio::null())
            .status()
            .context("cargo builds Citrus for this machine")?,
        Some(platform) => Command::new("docker")
            .args(["run", "--rm", "--platform", platform])
            .arg("-v")
            .arg(format!("{}:/out", staging.display()))
            .args([
                "-v",
                &format!("{DOCKER_CARGO_REGISTRY}:/usr/local/cargo/registry"),
                "-v",
                &format!("{DOCKER_CARGO_GIT}:/usr/local/cargo/git"),
                "-v",
                &format!("{DOCKER_CARGO_TARGET}:/citrus-target"),
                "-e",
                "CARGO_TARGET_DIR=/citrus-target",
                "-e",
                &format!("CITRUS_BUILD_COMMIT={version}"),
                "rust:1-bookworm",
                "cargo",
                "install",
                "--quiet",
                "--locked",
                "--git",
                REPOSITORY,
                "--rev",
                version,
                "--profile",
                "fast",
                "--root",
                "/out",
            ])
            .stdin(Stdio::null())
            .status()
            .context("docker builds Citrus for the containers")?,
    };
    if !status.success() || !staging.join("bin/citrus").exists() {
        let _ = std::fs::remove_dir_all(&staging);
        bail!("could not build Citrus {version} for {platform}");
    }
    std::fs::create_dir_all(dir.parent().context("bin dir")?)?;
    if std::fs::rename(&staging, &dir).is_err() {
        // Another agent on this machine built it first.
        let _ = std::fs::remove_dir_all(&staging);
    }
    // The other agents take this build instead of compiling it again.
    if let Some(url) = url()
        && let Ok(mut client) = connect(&url)
    {
        let _ = store_binary(&mut client, version, &platform, &binary);
    }
    Ok(binary)
}

/// Keep `file` as the build of `commit` for `platform` unless one is held.
fn store_binary(client: &mut Client, commit: &str, platform: &str, file: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let data = std::fs::read(file)?;
    let sha = hex::encode(Sha256::digest(&data));
    client.execute(
        "insert into citrus.binaries (commit_sha, platform, sha256, data) values ($1, $2, $3, $4)
         on conflict (commit_sha, platform) do nothing",
        &[&commit, &platform, &sha, &data],
    )?;
    Ok(sha)
}

/// A published build of `commit` for `platform`, written to `to` (checked
/// against its sha256); false when the pool holds none.
fn fetch_binary(client: &mut Client, commit: &str, platform: &str, to: &Path) -> Result<bool> {
    use sha2::{Digest, Sha256};
    let Some(row) = client.query_opt(
        "select sha256, data from citrus.binaries where commit_sha = $1 and platform = $2",
        &[&commit, &platform],
    )?
    else {
        return Ok(false);
    };
    let (expected, data): (String, Vec<u8>) = (row.get(0), row.get(1));
    if hex::encode(Sha256::digest(&data)) != expected {
        bail!("the pool's Citrus {commit} for {platform} fails its checksum");
    }
    // Stored under the wrong key (a build that reported another commit):
    // not taken, the caller builds the commit itself.
    check_binary(&data, commit, platform)
        .with_context(|| format!("the pool's Citrus {commit} for {platform} is not that build"))?;
    let dir = to.parent().context("binary dir")?;
    std::fs::create_dir_all(dir)?;
    let staging = dir.join(format!(".citrus-{}", std::process::id()));
    std::fs::write(&staging, &data)?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o755))?;
    std::fs::rename(&staging, to)?;
    Ok(true)
}

/// A published build of `commit` for `platform`, written to `to`; false when
/// there is no pool or it holds none.
pub fn fetch_published(commit: &str, platform: &str, to: &Path) -> Result<bool> {
    let Some(url) = url() else { return Ok(false) };
    let mut client = connect(&url)?;
    fetch_binary(&mut client, commit, platform, to)
}

/// `file --version` as that build says it, not a build it hands over to: a
/// pool executor sets CITRUS_BIN, and a pinned checkout names its own build.
/// 2026-11-28 a build of 241cb0b answered through the executor's CITRUS_BIN
/// and was published as cf1d1df.
fn own_version(file: &Path) -> Result<String> {
    let output = Command::new(file)
        .arg("--version")
        .env_remove("CITRUS_BIN")
        .env("CITRUS_NO_PIN", "1")
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("run {} --version", file.display()))?;
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Publish a Citrus build to the pool under the commit it reports
/// (`citrus --version`) and `platform` (default: this machine's). The first
/// build of a commit stays: whoever took it keeps the same bytes.
pub fn publish_binary(file: &Path, platform: Option<&str>) -> Result<(String, String, String)> {
    let own = format!("{}-{}", os_label(), arch());
    let platform = platform.map(str::to_owned).unwrap_or_else(|| own.clone());
    // A cross-compiled build cannot run here: its `--version` text is read
    // from its bytes instead.
    let text = if platform == own {
        own_version(file)?
    } else {
        embedded_version(&std::fs::read(file)?).unwrap_or_default()
    };
    let commit = text
        .split(['(', ')'])
        .nth(1)
        .filter(|commit| commit.len() == 40 && commit.chars().all(|c| c.is_ascii_hexdigit()))
        .with_context(|| {
            format!(
                "{} reports no clean commit: {}",
                file.display(),
                text.trim()
            )
        })?
        .to_owned();
    // What it says when run must be what its bytes say, for this key.
    check_binary(&std::fs::read(file)?, &commit, &platform)?;
    let url = url()
        .or_else(|| {
            std::env::var("CITRUS_AGENT_POOL")
                .ok()
                .filter(|value| !value.is_empty())
        })
        .context("no pool: set CITRUS_POOL or ~/.config/citrus/pool")?;
    let mut client = connect(&url)?;
    let sha = store_binary(&mut client, &commit, &platform, file)?;
    Ok((commit, platform, sha))
}

/// That `bytes` are a Citrus build of `commit`, and for `platform` when their
/// header tells (64-bit ELF or Mach-O).
fn check_binary(bytes: &[u8], commit: &str, platform: &str) -> Result<()> {
    // A build holds its version text more than once (clap's and its own):
    // every one names the same commit.
    let versions = embedded_versions(bytes);
    anyhow::ensure!(!versions.is_empty(), "the file carries no Citrus version");
    if let Some(other) = versions
        .iter()
        .find(|version| !version.ends_with(&format!("({commit})")))
    {
        bail!("the build is {other}, not {commit}");
    }
    if let Some(found) = binary_platform(bytes) {
        anyhow::ensure!(
            found == platform,
            "the build is for {found}, not {platform}"
        );
    }
    Ok(())
}

/// `linux-x86_64`, `macos-aarch64`… of a 64-bit ELF or Mach-O executable.
fn binary_platform(bytes: &[u8]) -> Option<String> {
    let u16_at = |at: usize| Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?));
    let u32_at = |at: usize| Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
    let (os, arch) =
        if bytes.starts_with(b"\x7fELF") && bytes.get(4) == Some(&2) && bytes.get(5) == Some(&1) {
            let arch = match u16_at(18)? {
                0x3e => "x86_64",
                0xb7 => "aarch64",
                _ => return None,
            };
            ("linux", arch)
        } else if bytes.starts_with(&[0xcf, 0xfa, 0xed, 0xfe]) {
            let arch = match u32_at(4)? {
                0x0100_0007 => "x86_64",
                0x0100_000c => "aarch64",
                _ => return None,
            };
            ("macos", arch)
        } else {
            return None;
        };
    Some(format!("{os}-{arch}"))
}

/// The `X.Y.Z (<commit>)` version text a Citrus binary carries (`--version`).
fn embedded_version(bytes: &[u8]) -> Option<String> {
    embedded_versions(bytes).into_iter().next()
}

/// Every `X.Y.Z (<commit>)` text in `bytes`, in order.
fn embedded_versions(bytes: &[u8]) -> Vec<String> {
    let hex = |c: &u8| c.is_ascii_hexdigit() && !c.is_ascii_uppercase();
    bytes
        .windows(42)
        .enumerate()
        .filter_map(|(at, window)| {
            if window[0] != b'(' || window[41] != b')' || !window[1..41].iter().all(hex) {
                return None;
            }
            // Preceded by "<digits>.<digits>.<digits> ".
            let head = &bytes[at.saturating_sub(16)..at];
            let head = std::str::from_utf8(head).ok()?;
            let version = head
                .rsplit(|c: char| !(c.is_ascii_digit() || c == '.' || c == ' '))
                .next()?;
            let version = version.trim();
            (version.split('.').count() == 3 && head.ends_with(' '))
                .then(|| format!("{version} ({})", String::from_utf8_lossy(&window[1..41])))
        })
        .collect()
}

/// Published Citrus builds, newest first: commit, platform, sha256, bytes.
pub fn binaries() -> Result<Vec<(String, String, String, i64)>> {
    let url = url().context("no pool: set CITRUS_POOL or ~/.config/citrus/pool")?;
    let mut client = connect(&url)?;
    Ok(client
        .query(
            "select commit_sha, platform, sha256, octet_length(data)::bigint from citrus.binaries
             order by created desc limit 50",
            &[],
        )?
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
        .collect())
}

/// The image of a run, built on this machine (Docker's cache keeps it cheap).
fn build_image(tree: &Path, image: &crate::model::Image) -> Result<String> {
    let mut command = Command::new("docker");
    command
        .args(["build", "-q", "-f"])
        .arg(tree.join(&image.dockerfile));
    if let Some(target) = &image.target {
        command.args(["--target", target]);
    }
    let output = command
        .arg(tree.join(&image.context))
        .stdin(Stdio::null())
        .output()
        .context("docker build")?;
    if !output.status.success() {
        let text = String::from_utf8_lossy(&output.stderr);
        let tail: Vec<&str> = text.lines().rev().take(20).collect();
        bail!(
            "docker build of {} failed:\n{}",
            image.dockerfile,
            tail.into_iter().rev().collect::<Vec<_>>().join("\n")
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn image_config(image: &str) -> Result<(String, String)> {
    let output = Command::new("docker")
        .args([
            "image",
            "inspect",
            "--format",
            "{{println .Config.User}}{{range .Config.Env}}{{println .}}{{end}}",
            image,
        ])
        .stdin(Stdio::null())
        .output()
        .context("inspect the Docker check image's environment")?;
    if !output.status.success() {
        bail!("cannot inspect the environment of Docker image {image}");
    }
    let output = String::from_utf8_lossy(&output.stdout);
    let (user, environment) = output.split_once('\n').context("Docker image config")?;
    Ok((user.to_owned(), environment.to_owned()))
}

fn target_names(environment: &str) -> Vec<String> {
    let mut names = crate::slots::target_dirs(environment);
    if !names.iter().any(|name| name == "cargo-target") {
        names.insert(0, "cargo-target".to_owned());
    }
    names
}

const DOCKER_CHECK_CACHE: &str = "citrus-cache";
const DOCKER_CARGO_TARGET: &str = "citrus-build-target";
const DOCKER_CARGO_REGISTRY: &str = "citrus-cargo-registry";
const DOCKER_CARGO_GIT: &str = "citrus-cargo-git";

fn cargo_home(environment: &str, home: &str) -> String {
    let absolute = |name| {
        environment
            .lines()
            .filter_map(|line| line.split_once('='))
            .find_map(|(key, value)| {
                (key == name && value.starts_with('/') && !value.contains([',', ':']))
                    .then_some(value.trim_end_matches('/'))
            })
    };
    absolute("CARGO_HOME")
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{}/.cargo", absolute("HOME").unwrap_or(home)))
}

fn check_cache_identity(image: &str, user: &str) -> Result<(String, String)> {
    if matches!(user, "" | "0" | "root" | "0:0" | "root:root") {
        return Ok(("0:0".into(), "/root".into()));
    }
    let output = Command::new("docker")
        .args([
            "run",
            "--rm",
            "--network",
            "none",
            "--entrypoint",
            "/bin/sh",
            image,
            "-c",
        ])
        .arg("printf '%s:%s\\n%s\\n' \"$(id -u)\" \"$(id -g)\" \"$HOME\"")
        .stdin(Stdio::null())
        .output()
        .context("resolve the Docker check user's cache permissions")?;
    let result = String::from_utf8_lossy(&output.stdout);
    let (owner, home) = result
        .trim_end()
        .split_once('\n')
        .context("Docker check UID, GID and home")?;
    let valid_number = |id: &str| id.parse::<u32>().is_ok();
    if !output.status.success()
        || !owner
            .split_once(':')
            .is_some_and(|(uid, gid)| valid_number(uid) && valid_number(gid))
        || !home.starts_with('/')
        || home.contains([',', ':', '\n'])
    {
        bail!("could not resolve cache permissions for image {image}");
    }
    Ok((owner.into(), home.trim_end_matches('/').into()))
}

fn volume_subpath(volume: &str, path: &str, destination: &str) -> String {
    format!("type=volume,source={volume},target={destination},volume-subpath={path},volume-nocopy")
}

fn target_mount(repo: &str, name: &str, destination: &str) -> String {
    volume_subpath(
        DOCKER_CARGO_TARGET,
        &format!("checks/{repo}/{name}"),
        destination,
    )
}

#[test]
fn docker_check_cache_matches_garvis_runner_environment() {
    let env = "CARGO_HOME=/citrus-cache/cargo-home\nCARGO_TARGET_DIR=/citrus-cache/cargo-target\nCLYERBOT_CARGO_TARGET_DIR=/citrus-cache/cargo-target-clyerbot";
    assert_eq!(cargo_home(env, "/root"), "/citrus-cache/cargo-home");
    assert_eq!(cargo_home("HOME=/home/ci", "/root"), "/home/ci/.cargo");
    assert_eq!(cargo_home("", "/home/runner"), "/home/runner/.cargo");
    assert_eq!(target_names(env), ["cargo-target", "cargo-target-clyerbot"]);
    assert_eq!(
        target_mount("garvis-hash", "cargo-target", "/citrus-cache/cargo-target"),
        "type=volume,source=citrus-build-target,target=/citrus-cache/cargo-target,volume-subpath=checks/garvis-hash/cargo-target,volume-nocopy"
    );
}

fn docker_check_cache_unused(repo: &str) -> bool {
    Command::new("docker")
        .args([
            "ps",
            "-aq",
            "--filter",
            &format!("label=citrus.check-cache={repo}"),
        ])
        .stdin(Stdio::null())
        .output()
        .is_ok_and(|output| output.status.success() && output.stdout.trim_ascii().is_empty())
}

fn prepare_check_cache(
    image: &str,
    repo: &str,
    owner: &str,
    scope: Option<&str>,
    targets: &[String],
) -> Result<()> {
    let mut command = Command::new("docker");
    command
        .args([
            "run",
            "--rm",
            "--network",
            "none",
            "--user",
            "0:0",
            "--entrypoint",
            "/bin/sh",
        ])
        .arg("--mount")
        .arg(format!(
            "type=volume,source={DOCKER_CARGO_TARGET},target=/target,volume-nocopy"
        ))
        .arg("--mount")
        .arg(format!(
            "type=volume,source={DOCKER_CHECK_CACHE},target=/cache,volume-nocopy"
        ));
    if scope.is_some() {
        for (volume, destination) in [
            (DOCKER_CARGO_REGISTRY, "/registry"),
            (DOCKER_CARGO_GIT, "/git"),
        ] {
            command.arg("--mount").arg(format!(
                "type=volume,source={volume},target={destination},volume-nocopy"
            ));
        }
    }
    command
        .args([
            image,
            "-c",
            "owner=$1; shift; mkdir -p -- \"$@\" && chown -- \"$owner\" \"$@\"",
            "citrus",
            owner,
        ])
        .arg(format!("/cache/{repo}"))
        .args(
            targets
                .iter()
                .map(|name| format!("/target/checks/{repo}/{name}")),
        )
        .stdin(Stdio::null());
    if let Some(scope) = scope {
        command.args([format!("/registry/{scope}"), format!("/git/{scope}")]);
    }
    let status = command.status()?;
    if !status.success() {
        bail!("cannot prepare the Docker check cache for {repo}");
    }
    Ok(())
}

/// Run after the executor and its test stacks have stopped, under the same
/// slot lock. The helper uses only the target volume and the existing image.
fn trim_check_targets(
    slot: &crate::slots::Slot,
    lease: &std::fs::File,
    image: &str,
    repo: &str,
    targets: &[String],
    limit_gib: u64,
) {
    // A disconnected Docker client can leave its repository subtree in use.
    if !docker_check_cache_unused(repo) || !crate::slots::volume_unused(DOCKER_CARGO_TARGET) {
        return;
    }
    let limit_kib = limit_gib.saturating_mul(1 << 20) / targets.len().max(1) as u64;
    for name in targets {
        let mut command = Command::new("docker");
        command
            .args(["run", "--rm", "--network", "none", "--user", "0:0"])
            .args(["--entrypoint", "/bin/sh", "--workdir", "/target", "--mount"])
            .arg(target_mount(repo, name, "/target"))
            .args([image, "-c", include_str!("trim-cargo-target.sh"), "citrus"])
            .arg(limit_kib.to_string())
            .stdin(Stdio::null());
        inherit_fd(&mut command, slot.lock_fd());
        use std::os::fd::AsRawFd;
        inherit_fd(&mut command, lease.as_raw_fd());
        match command.output() {
            Ok(output) if output.status.success() => {
                for line in String::from_utf8_lossy(&output.stdout).lines() {
                    eprintln!("citrus agent: {repo}/{name}: {line}");
                }
            }
            Ok(output) => eprintln!(
                "citrus agent: trim {repo}/{name}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
            Err(error) => eprintln!("citrus agent: trim {repo}/{name}: {error}"),
        }
    }
}

fn execute(
    client: &mut Client,
    machine: &Machine,
    run: &RunRow,
    checks: &[String],
    batch: &str,
    free: &AtomicUsize,
    (released, mut reservation): (
        &mut Vec<String>,
        Option<&mut crate::resource_budget::Reservation>,
    ),
) -> Result<()> {
    emit(
        client,
        &run.id,
        &machine.name,
        &[
            "CITRUS_RUNNING".to_owned(),
            format!("CITRUS_STAGE {} runs {}", machine.name, checks.join(", ")),
        ],
    )?;
    // A tree of its own for the batch, at a path that stays the same between runs.
    // The quick place keeps its own: both ordinary trees are in long checks.
    let trees = short_hash(&run.repo);
    let slot = crate::slots::claim_by_priority(
        &machine.cache.join("slots").join(if run.quick {
            format!("{trees}-quick")
        } else {
            trees
        }),
        if run.quick || !another_tree(tree_space(&machine.cache), run.priority) {
            1
        } else if cfg!(target_os = "macos") && run.image.is_none() {
            machine.slots.min(2)
        } else {
            machine.slots
        },
        &checks.join(","),
        run.priority,
    )?;
    emit(
        client,
        &run.id,
        &machine.name,
        &[format!(
            "CITRUS_STAGE {} fetches the snapshot",
            machine.name
        )],
    )?;
    slot.name_holder(&run.id);
    let (mirror, tree) = checkout(machine, run, &slot)?;
    let in_container = run.image.is_some() && machine.docker && !run.low_priority;
    // The tree must stay the run's commit until the batch's last check ends:
    // the executor checks that before and after each step, and `citrus lane
    // run` once it holds a lane (after a wait of hours, 2026-12-01).
    let own = slot.dir().join("own");
    let _ = std::fs::remove_file(&own);
    // The commit as Git names it after the checkout (a full id).
    let head = git_at(&tree, &["rev-parse", "HEAD"])?;
    let guard = (!in_container).then(|| crate::slots::Guard::new(&tree, &head, Some(&own)));
    if let Some(guard) = &guard {
        // What the checkout's machine files changed is the batch's own.
        guard.record();
    }
    let platform = if in_container {
        docker_platform()
    } else {
        None
    };
    let exe = executor(machine, &run.version, platform.as_deref(), &mut |what| {
        emit(
            client,
            &run.id,
            &machine.name,
            &[format!("CITRUS_STAGE {} {what}", machine.name)],
        )
    })?;
    // What each check brings back when it passes (#[outputs]).
    let outputs: BTreeMap<String, Vec<String>> = client
        .query(
            "select check_name, outputs from citrus.jobs where run = $1 and check_name = any($2)",
            &[&run.id, &checks],
        )?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    let jobs = checks.len().to_string();
    let mut args: Vec<String> = vec![
        "run".into(),
        "--local".into(),
        "--force".into(),
        "--text".into(),
        "--jobs".into(),
        jobs,
    ];
    if !run.profile.is_empty() {
        args.extend(["--profile".into(), run.profile.clone()]);
    }
    args.extend(checks.iter().cloned());
    let shared = machine.cache.join("shared").join(short_hash(&run.repo));
    std::fs::create_dir_all(&shared)?;
    let env: Vec<(String, String)> = vec![
        ("CITRUS_PROTOCOL".into(), "1".into()),
        ("CITRUS_AGENT".into(), format!("pool:{}", machine.name)),
        ("CITRUS_POOL".into(), String::new()),
        // Only `citrus pool publish` reads it: a check that builds Citrus
        // publishes that build; nested runs stay off the pool.
        ("CITRUS_AGENT_POOL".into(), url().unwrap_or_default()),
        ("CITRUS_POOL_SHARE".into(), machine.share.to_string()),
        // Names per-run resources (Compose projects, ports) on a shared machine.
        ("CITRUS_POOL_RUN".into(), batch.to_owned()),
        ("CITRUS_RUN_PRIORITY".into(), run.priority.to_string()),
        // Containers a check starts (its test database, S3) go into the
        // agent's cgroup too: `cgroup_parent: ${CITRUS_CGROUP_PARENT:-}`.
        (
            "CITRUS_CGROUP_PARENT".into(),
            std::env::var("CITRUS_AGENT_CGROUP_PARENT").unwrap_or_default(),
        ),
        // The executor's own state: a throwaway schema of the pool's database,
        // dropped when the batch ends (the requester keeps the results).
        ("CITRUS_STATE".into(), url().unwrap_or_default()),
        ("CITRUS_STATE_SCHEMA".into(), batch_schema(batch)),
        // The repository's own launcher (bin/citrus) runs this build too.
        (
            "CITRUS_BIN".into(),
            if in_container {
                "/usr/local/bin/citrus-pool".to_owned()
            } else {
                exe.to_string_lossy().into_owned()
            },
        ),
        (
            "CITRUS_POOL_CACHE".into(),
            shared.to_string_lossy().into_owned(),
        ),
    ];
    let name = format!("citrus-{}-{}", run.id, short_hash(&checks.join(",")));
    // Docker Desktop shares host folders through a file system on which mmap
    // fails with SIGBUS (pnpm, linkers): there the tree is copied into a
    // volume for the batch, mounted at the same path.
    let desktop = in_container && std::env::consts::OS != "linux";
    let tree_volume = desktop.then(|| format!("{name}-tree"));
    let mut command;
    let mut repo_cache = short_hash(&run.repo);
    let mut check_targets = None;
    let mut shared_cargo_lease = None;
    let mut envfile: Option<EnvFile> = None;
    if in_container {
        emit(
            client,
            &run.id,
            &machine.name,
            &[format!("CITRUS_STAGE {} prepares the image", machine.name)],
        )?;
        let image = build_image(&tree, run.image.as_ref().context("image")?)?;
        let (user, environment) = image_config(&image)?;
        let (owner, home) = check_cache_identity(&image, &user)?;
        let user_key = owner.replace(':', "-");
        let user_scope = (owner != "0:0").then(|| format!("users/{user_key}"));
        if user_scope.is_some() {
            repo_cache.push_str(&format!("-{user_key}"));
        }
        let target_names = target_names(&environment);
        let cargo_home = cargo_home(&environment, &home);
        let configured_target = environment
            .lines()
            .any(|line| line.starts_with("CARGO_TARGET_DIR="));
        let uses_cargo = tree.join("Cargo.toml").exists() || configured_target;
        let lease =
            crate::worktree_cache::docker_lease(&format!("check-cache-{repo_cache}"), false)?;
        if !docker_check_cache_unused(&repo_cache) {
            bail!("Docker check cache {repo_cache} is still in use by an earlier batch");
        }
        prepare_check_cache(
            &image,
            &repo_cache,
            &owner,
            user_scope.as_deref(),
            &target_names,
        )?;
        shared_cargo_lease = Some(lease);
        command = Command::new("docker");
        command.args([
            "run",
            "--rm",
            "--init",
            "--name",
            &name,
            "--network",
            "host",
        ]);
        command
            .arg("--label")
            .arg(format!("citrus.check-cache={repo_cache}"));
        if !configured_target {
            command.args(["-e", "CARGO_TARGET_DIR=/citrus-cache/cargo-target"]);
        }
        command.arg("--cpus").arg(machine.share.to_string());
        // All batches together stay within the share: a cgroup (systemd
        // slice) the agent's installer caps at it.
        if let Some(parent) =
            std::env::var_os("CITRUS_AGENT_CGROUP_PARENT").filter(|value| !value.is_empty())
        {
            command.arg("--cgroup-parent").arg(parent);
        }
        if let Some(volume) = &tree_volume {
            let copied = Command::new("docker")
                .args(["run", "--rm", "--entrypoint", "sh", "-v"])
                .arg(format!("{}:/citrus-source:ro", tree.display()))
                .arg("-v")
                .arg(format!("{volume}:{}", tree.display()))
                .arg(&image)
                .arg("-c")
                .arg(format!(
                    "cp -a /citrus-source/. {0}/{1}",
                    shell_quote(&tree.to_string_lossy()),
                    if uses_cargo {
                        // Cargo trusts source mtimes. A shared target must not
                        // reuse local crate builds from another slot's tree.
                        format!(
                            " && find {} -name .git -prune -o -type f -exec touch -m {{}} +",
                            shell_quote(&tree.to_string_lossy())
                        )
                    } else {
                        String::new()
                    },
                ))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .status()
                .context("copy the tree into a volume")?;
            if !copied.success() {
                bail!("could not copy the tree into the volume {volume}");
            }
            command
                .arg("-v")
                .arg(format!("{volume}:{}", tree.display()));
        } else {
            if uses_cargo {
                let touched = Command::new("find")
                    .arg(&tree)
                    .args([
                        "-name", ".git", "-prune", "-o", "-type", "f", "-exec", "touch", "-m",
                        "{}", "+",
                    ])
                    .status()
                    .context("refresh Cargo source mtimes for the shared target")?;
                if !touched.success() {
                    bail!(
                        "could not refresh Cargo source mtimes in {}",
                        tree.display()
                    );
                }
            }
            command.arg("-v").arg(format!("{0}:{0}", tree.display()));
        }
        command.arg("-v").arg(format!("{0}:{0}", mirror.display()));
        // Keep repository caches in directories in fixed host-wide volumes.
        // The registry and Git caches also serve the executor bootstrap.
        command.arg("--mount").arg(volume_subpath(
            DOCKER_CHECK_CACHE,
            &repo_cache,
            "/citrus-cache",
        ));
        for (volume, directory) in [
            (DOCKER_CARGO_REGISTRY, "registry"),
            (DOCKER_CARGO_GIT, "git"),
        ] {
            let destination = format!("{cargo_home}/{directory}");
            if let Some(scope) = &user_scope {
                command
                    .arg("--mount")
                    .arg(volume_subpath(volume, scope, &destination));
            } else {
                command.arg("-v").arg(format!("{volume}:{destination}"));
            }
        }
        for name in &target_names {
            command.arg("--mount").arg(target_mount(
                &repo_cache,
                name,
                &format!("/citrus-cache/{name}"),
            ));
        }
        command
            .arg("-v")
            .arg(format!("{}:/usr/local/bin/citrus-pool:ro", exe.display()))
            // Checks call `citrus` like anywhere else.
            .arg("-v")
            .arg(format!("{}:/usr/local/bin/citrus:ro", exe.display()))
            .args(["-v", "/var/run/docker.sock:/var/run/docker.sock"])
            .arg("-w")
            .arg(&tree);
        let env: Vec<(String, String)> = env
            .iter()
            .map(|(key, value)| {
                let value = if key == "CITRUS_POOL_CACHE" {
                    "/citrus-cache".to_owned()
                } else {
                    value.clone()
                };
                (key.clone(), value)
            })
            .collect();
        envfile = Some(EnvFile::pass(
            &mut command,
            &machine.cache.join("tmp"),
            &name,
            &env,
        )?);
        // The tree belongs to the agent's user, not the container's.
        command.args([
            "-e",
            "GIT_CONFIG_COUNT=1",
            "-e",
            "GIT_CONFIG_KEY_0=safe.directory",
            "-e",
            "GIT_CONFIG_VALUE_0=*",
        ]);
        check_targets = Some((image.clone(), target_names));
        command.arg(image).args(with_prepare(
            &run.prepare,
            "/usr/local/bin/citrus-pool",
            &args,
        ));
    } else {
        let argv = with_prepare(&run.prepare, &exe.to_string_lossy(), &args);
        command = Command::new(&argv[0]);
        command.args(&argv[1..]).current_dir(&tree);
        let target = slot.cache("cargo-target");
        std::fs::create_dir_all(&target)?;
        command.env("CARGO_TARGET_DIR", target);
        // A pool check builds each commit once: incremental sessions only grow
        // the slot's target (a third of a 15 GiB debug target, 16.12). A check
        // that wants them sets CARGO_INCREMENTAL itself.
        if std::env::var_os("CARGO_INCREMENTAL").is_none() {
            command.env("CARGO_INCREMENTAL", "0");
        }
        for (key, value) in &env {
            command.env(key, value);
        }
        if guard.is_some() {
            command
                .env(crate::slots::ENV_COMMIT, &head)
                .env(crate::slots::ENV_TREE, &tree)
                .env(crate::slots::ENV_OWN, &own);
        }
        // Checks call `citrus` like anywhere else: this run's build first.
        if let Some(dir) = exe.parent() {
            let path = std::env::var_os("PATH").unwrap_or_default();
            let mut paths = vec![dir.to_path_buf()];
            let shims = home().join(".local/lib/citrus/lane/agent-bin");
            if cfg!(target_os = "macos") && shims.join("citrus").is_file() {
                paths.insert(0, shims);
            }
            paths.extend(std::env::split_paths(&path));
            command.env("PATH", std::env::join_paths(paths)?);
        }
        command.env_remove("CITRUS_POOL");
    }
    // One pipe for stdout and stderr keeps the lines in order.
    let mut wrapper = Command::new("sh");
    wrapper
        .arg("-c")
        .arg("exec \"$@\" 2>&1")
        .arg("citrus-agent");
    if run.low_priority {
        wrapper.args(["/usr/bin/nice", "-n", "10"]);
    }
    wrapper
        .arg(command.get_program())
        .args(command.get_args())
        .envs(
            command
                .get_envs()
                .filter_map(|(key, value)| value.map(|value| (key.to_owned(), value.to_owned()))),
        )
        .env_remove("CITRUS_POOL")
        .current_dir(command.get_current_dir().unwrap_or(Path::new(".")))
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    // The Docker client lives exactly as long as the container: holding the
    // slot's lock too, it keeps the slot claimed while the container uses it
    // even if this agent dies first (the kernel lets go of the agent's lock
    // then). A native executor does not get it: a daemon a build starts
    // (sccache) would keep it, and the slot, forever.
    if in_container {
        inherit_fd(&mut wrapper, slot.lock_fd());
        if let Some(lease) = &shared_cargo_lease {
            use std::os::fd::AsRawFd;
            inherit_fd(&mut wrapper, lease.as_raw_fd());
        }
    }
    if let Some(lease) = reservation.as_ref()
        && !in_container
    {
        lease.configure(&mut wrapper);
    }
    let mut executor = Executor {
        child: wrapper.spawn().context("start the executor")?,
        container: in_container.then(|| name.clone()),
        batch: batch.to_owned(),
        ended: false,
        local: (!in_container).then(|| LocalRun {
            exe: exe.clone(),
            tree: tree.clone(),
            env: env.clone(),
            id: None,
        }),
    };
    if let Some(lease) = reservation.as_mut() {
        lease.attach(executor.child.id())?;
    }
    let mut usage = crate::resource_budget::Monitor::default();
    let resource_started = Instant::now();
    // The hung watch: a check's clock starts when its commands do and stops
    // while it waits for a lane.
    let norms = hung_norms(client, run, checks)?;
    let scale = hung_scale();
    let mut clocks: BTreeMap<String, Clock> = BTreeMap::new();
    let mut watched = Instant::now();
    let mut hung: Vec<String> = Vec::new();
    let mut hung_lines: Vec<String> = Vec::new();
    let (sender, receiver) = mpsc::channel::<String>();
    let stdout = executor.child.stdout.take().context("no stdout")?;
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    let mut reported: BTreeMap<String, (String, Option<f32>)> = BTreeMap::new();
    let mut pending: Vec<String> = Vec::new();
    let mut flushed = Instant::now();
    let mut looked = Instant::now();
    let mut cancelled = false;
    let mut stopped = false;
    // Its run needs none of these checks any more (`Lost`).
    let mut dropped = false;
    let mut gone: Option<Instant> = None;
    let mut abandoned = false;
    loop {
        if reservation.is_some() && !in_container {
            usage.tick(executor.child.id());
        }
        // The client has read the environment once the container exists.
        if envfile.as_ref().is_some_and(EnvFile::read) {
            envfile = None;
        }
        match receiver.recv_timeout(Duration::from_millis(250)) {
            Ok(line) => {
                if let Some(target) = line.strip_prefix("CITRUS_BEGIN target=") {
                    let target = target.trim();
                    if checks.iter().any(|check| check == target) {
                        clocks.entry(target.to_owned()).or_insert_with(Clock::begin);
                    }
                    continue;
                }
                if let Some(local) = executor.local.as_mut()
                    && local.id.is_none()
                {
                    local.id = local_run_id(&line);
                }
                // What a stopped batch's executor says about its checks is
                // not their result: the agent reports them.
                if (!hung.is_empty() || dropped)
                    && line
                        .strip_prefix("CITRUS_TARGET target=")
                        .is_some_and(|rest| {
                            checks
                                .iter()
                                .any(|check| rest.split_whitespace().next() == Some(check.as_str()))
                        })
                {
                    continue;
                }
                if let Some(rest) = line.strip_prefix("CITRUS_TARGET ") {
                    let field = |name: &str| {
                        rest.split_whitespace()
                            .find_map(|part| part.strip_prefix(name))
                            .map(str::to_owned)
                    };
                    if let (Some(target), Some(status)) = (field("target="), field("status="))
                        && status != "START"
                    {
                        let seconds = field("seconds=").and_then(|value| value.parse().ok());
                        let passed = status == "PASS";
                        reported.insert(target.clone(), (status, seconds));
                        // The result is final: report it and free its slot now.
                        if checks.contains(&target) && !released.contains(&target) {
                            if passed
                                && let Some(globs) =
                                    outputs.get(&target).filter(|globs| !globs.is_empty())
                                && let Some(data) = pack_outputs(&tree, globs)?
                            {
                                client.execute(
                                    "update citrus.jobs set output = $3 where run = $1 and check_name = $2",
                                    &[&run.id, &target, &data],
                                )?;
                            }
                            pending.push(line);
                            emit(client, &run.id, &machine.name, &pending)?;
                            pending.clear();
                            flushed = Instant::now();
                            settle(client, &run.id, std::slice::from_ref(&target), &reported)?;
                            released.push(target);
                            free.fetch_add(1, Ordering::SeqCst);
                            continue;
                        }
                    }
                }
                pending.push(line);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if !pending.is_empty()
            && (flushed.elapsed() >= Duration::from_millis(300) || pending.len() >= 200)
        {
            emit(client, &run.id, &machine.name, &pending)?;
            pending.clear();
            flushed = Instant::now();
        }
        if !cancelled && STOP.load(Ordering::SeqCst) {
            cancelled = true;
            stopped = true;
            executor.kill();
        }
        if !cancelled && watched.elapsed() >= Duration::from_secs(2) {
            watched = Instant::now();
            let uses = if in_container {
                Vec::new()
            } else {
                crate::lanes::uses_under(&tree)
            };
            for (check, clock) in clocks.iter_mut() {
                if released.contains(check) {
                    continue;
                }
                // A lane command that names no check of the batch (an older
                // executor, a label of its own) counts for every check.
                let mine: Vec<&crate::lanes::Use> = uses
                    .iter()
                    .filter(|used| used.check == *check || !checks.contains(&used.check))
                    .collect();
                let waiting = !mine.is_empty() && mine.iter().all(|used| used.waiting);
                clock.tick(waiting);
                if let Some(ttl) = mine
                    .iter()
                    .filter(|used| !used.waiting)
                    .map(|used| used.ttl)
                    .max()
                {
                    clock.lane_ttl = clock.lane_ttl.max(ttl);
                }
                let Some((typical, longest)) = norms.get(check) else {
                    continue;
                };
                let limit = hung_limit(*typical, *longest, clock.lane_ttl, scale);
                if !waiting && clock.ran > limit {
                    hung.push(check.clone());
                    hung_lines.push(format!(
                        "{check} hung: it ran {:.0} min (not counting {:.0} min waiting for a lane), its passes take about {:.0} min, the longest {:.0} min",
                        clock.ran / 60.0,
                        clock.waited / 60.0,
                        typical / 60.0,
                        longest / 60.0
                    ));
                }
            }
            if !hung.is_empty() {
                cancelled = true;
                executor.kill();
            }
        }
        if !cancelled && looked.elapsed() >= Duration::from_secs(2) {
            looked = Instant::now();
            let state: String = client
                .query_one("select state from citrus.runs where id = $1", &[&run.id])?
                .get(0);
            let rest: Vec<&String> = checks
                .iter()
                .filter(|check| !released.contains(check))
                .collect();
            let mine: i64 = client
                .query_one(
                    "select count(*) from citrus.jobs
                     where run = $1 and agent = $2 and state = 'claimed' and check_name = any($3)",
                    &[&run.id, &machine.name, &rest],
                )?
                .get(0);
            dropped = !rest.is_empty() && mine == 0;
            if state == "cancelled" || dropped {
                cancelled = true;
                executor.kill();
            }
        }
        // A descendant (a build server, a zombie's orphan) can keep the pipe
        // open after the executor is gone or killed; the slot then stays
        // "running" forever. The pipe gets a grace period, then the run ends.
        if gone.is_none() && (cancelled || matches!(executor.child.try_wait(), Ok(Some(_)))) {
            gone = Some(Instant::now());
        }
        if gone.is_some_and(|since| since.elapsed() >= Duration::from_secs(20)) {
            abandoned = true;
            eprintln!(
                "citrus agent {}: run {} — the executor is gone but its output stays open; ending the run (worker died)",
                machine.name, run.id
            );
            break;
        }
    }
    if !abandoned {
        let _ = reader.join();
    }
    // A killed executor is gone only when its container is: `Executor::drop`
    // waits for that.
    let status = if cancelled {
        let status = executor.child.wait()?;
        drop(envfile);
        drop(executor);
        status
    } else {
        drop(envfile);
        let status = executor.wait()?;
        drop(executor);
        status
    };
    if let Some(volume) = &tree_volume {
        let _ = Command::new("docker")
            .args(["volume", "rm", "-f", volume])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    if let (Some((image, targets)), Some(lease)) = (check_targets, shared_cargo_lease.as_ref()) {
        trim_check_targets(
            &slot,
            lease,
            &image,
            &repo_cache,
            &targets,
            machine.cargo_target_gib,
        );
    }
    if let Some(lease) = shared_cargo_lease {
        let _ = lease.set_modified(std::time::SystemTime::now());
    }
    // Also of a check stopped halfway: want of space is what stops one. A batch of several
    // does not tell which of them wrote it.
    if !in_container
        && let [check] = checks
        && resource_started.elapsed() >= Duration::from_secs(60)
    {
        let since = std::time::SystemTime::now() - resource_started.elapsed();
        let bytes = crate::growth::written(&slot.cache("cargo-target"), since);
        if let Err(error) = crate::growth::record(&machine.cache, check, bytes) {
            eprintln!("citrus agent {}: growth of {check}: {error}", machine.name);
        }
    }
    if stopped {
        emit(client, &run.id, &machine.name, &pending)?;
        return Err(Stopped.into());
    }
    if dropped {
        // Already settled by the run: no result of ours.
        return emit(client, &run.id, &machine.name, &pending);
    }
    if !hung.is_empty() {
        emit(client, &run.id, &machine.name, &pending)?;
        return Err(Hung {
            checks: hung,
            lines: hung_lines,
        }
        .into());
    }
    let code = status.code().unwrap_or(-1);
    let rest: Vec<String> = checks
        .iter()
        .filter(|check| !released.contains(check))
        .cloned()
        .collect();
    for check in &rest {
        if !reported.contains_key(check) {
            pending.push(format!(
                "CITRUS_TARGET target={check} status=FAIL exit={}",
                if code == 0 { 1 } else { code }
            ));
        }
    }
    emit(client, &run.id, &machine.name, &pending)?;
    if let Some(check) = reservation.and_then(|lease| lease.check.as_ref()) {
        let passed = reported
            .get(&check.label)
            .is_some_and(|(result, _)| result == "PASS");
        crate::lanes::record(&crate::lanes::Finished {
            lane: "pool".into(),
            priority: run.priority,
            label: check.label.clone(),
            wait: check.wait,
            run: resource_started.elapsed().as_secs_f64(),
            exit: Some(code),
            outcome: if passed { "passed" } else { "failed" }.into(),
            ended: crate::lanes::now(),
            resource_key: Some(check.key.clone()),
            peak: (!in_container).then_some(usage.peak),
            short_place: false,
            memory_mib: None,
            cpu_seconds: None,
            device_held: Default::default(),
        });
        if let Some(line) = usage.report(&check.label) {
            emit(client, &run.id, &machine.name, &[line])?;
        }
    }
    // Their slots come back in `work` once the batch is over.
    settle(client, &run.id, &rest, &reported)
}

/// Housekeeping any agent does: requeue stale checks, close abandoned runs,
/// drop old records and this machine's finished worktrees.
/// Batches this agent process runs now; anything of another batch is a leftover.
static ACTIVE: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// The pool run id (`r-YYYYMMDD-HHMMSS-xxxx`) a container or project name
/// carries, and the batch (`<run>-<process>-<n>`) when it names one.
fn pool_names(text: &str) -> Option<(String, Option<String>)> {
    let bytes = text.as_bytes();
    let shape = |at: usize| -> bool {
        let id = &bytes[at..];
        id.len() >= 22
            && id[0] == b'r'
            && id[1] == b'-'
            && id[2..10].iter().all(u8::is_ascii_digit)
            && id[10] == b'-'
            && id[11..17].iter().all(u8::is_ascii_digit)
            && id[17] == b'-'
            && id[18..22].iter().all(u8::is_ascii_hexdigit)
    };
    let start = (0..bytes.len()).find(|at| shape(*at))?;
    let run = text[start..start + 22].to_owned();
    let rest = &text[start + 22..];
    let batch = rest.strip_prefix('-').and_then(|rest| {
        let (process, number) = rest.split_once('-')?;
        let digits: String = number.chars().take_while(char::is_ascii_digit).collect();
        (process.len() == 6 && process.bytes().all(|b| b.is_ascii_hexdigit()) && !digits.is_empty())
            .then(|| format!("{run}-{process}-{digits}"))
    });
    Some((run, batch))
}

/// Containers, volumes and networks of pool batches that are not running in
/// this agent process (a killed agent, a batch that did not stop its test
/// stack) are removed: nothing a batch started outlives it. `keep` adds
/// batches to keep beside the running ones.
fn remove_leftovers(keep: &BTreeSet<String>) {
    // Agents a test starts share the machine's Docker with real batches.
    if std::env::var_os("CITRUS_TEST_POOL").is_some() {
        return;
    }
    let active: BTreeSet<String> = ACTIVE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .chain(keep)
        .cloned()
        .collect();
    let removed = remove_containers(|name, run, batch| match batch {
        Some(batch) => !active.contains(batch),
        None if name.starts_with("citrus-r-") => !active.iter().any(|batch| batch.starts_with(run)),
        None => false,
    });
    if !removed.is_empty() {
        eprintln!(
            "citrus agent: removed {} containers no running batch owns: {}",
            removed.len(),
            removed.join(", ")
        );
    }
}

/// The test stacks `batch` started (and left): they go with the batch.
fn remove_batch(batch: &str) {
    remove_containers(|_, _, named| named == Some(batch));
}

/// Removes the containers (and their Compose volumes and networks) of pool
/// batches `leftover(name, run, batch)` picks; returns their names.
fn remove_containers(leftover: impl Fn(&str, &str, Option<&str>) -> bool) -> Vec<String> {
    let Ok(output) = Command::new("docker")
        .args([
            "ps",
            "-a",
            "--format",
            "{{.ID}}\t{{.Names}}\t{{.Label \"com.docker.compose.project\"}}",
        ])
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let mut projects = BTreeSet::new();
    let mut removed = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut fields = line.split('\t');
        let (Some(id), Some(name)) = (fields.next(), fields.next()) else {
            continue;
        };
        let project = fields.next().unwrap_or("");
        let named = if project.is_empty() { name } else { project };
        let Some((run, batch)) = pool_names(named) else {
            continue;
        };
        // Only what pool batches start: executors `citrus-<run>-…` and test
        // stacks named after a batch.
        if !leftover(name, &run, batch.as_deref()) {
            continue;
        }
        let _ = Command::new("docker")
            .args(["rm", "-f", "-v", id])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        removed.push(name.to_owned());
        if !project.is_empty() {
            projects.insert(project.to_owned());
        }
    }
    for project in &projects {
        for kind in ["volume", "network"] {
            let Ok(output) = Command::new("docker")
                .args([kind, "ls", "-q", "--filter"])
                .arg(format!("label=com.docker.compose.project={project}"))
                .stderr(Stdio::null())
                .output()
            else {
                continue;
            };
            for item in String::from_utf8_lossy(&output.stdout).split_whitespace() {
                let _ = Command::new("docker")
                    .args([kind, "rm", item])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }
    removed
}

/// Free space the cache disk must keep before a batch starts.
fn disk_floor_gib() -> f64 {
    std::env::var("CITRUS_AGENT_MIN_FREE_GIB")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(10.0)
}

/// Free space that must be left once a check has written what it usually writes.
fn growth_floor_gib() -> f64 {
    std::env::var("CITRUS_AGENT_GROWTH_FLOOR_GIB")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(disk_floor_gib)
}

/// Whether a build of `priority` may use another tree than the first. Two do not both keep
/// their build cache on a nearly full Mac (`cache-caps.py`), so below 28 GiB only a release
/// may, and below 20 nothing (lead 25.12). Everything else waits for the first tree.
fn another_tree(free_gib: Option<u64>, priority: i32) -> bool {
    free_gib.is_none_or(|free| {
        free >= crate::sched::TWO_TREES_GIB
            || free >= crate::sched::TRIM_BELOW_GIB && crate::lanes::is_release(priority)
    })
}

/// When a batch of this agent last gave up waiting for a tree: something else builds there.
static NO_TREE: Mutex<Option<(Instant, String)>> = Mutex::new(None);

/// For a minute after that an agent short of space takes only releases: the next check
/// would take a lock or memory from what builds in the tree, and wait like the last one.
fn no_tree_lately(at: Option<Instant>, now: Instant) -> bool {
    cfg!(target_os = "macos")
        && at.is_some_and(|at| now.saturating_duration_since(at) < crate::slots::TREE_WAIT)
}

/// Free space where the number of trees depends on it.
fn tree_space(cache: &Path) -> Option<u64> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    crate::disk::free_bytes(cache).map(|free| free >> 30)
}

/// A check held for space this long goes alone, as before there were estimates: the caps
/// and other cleaners had their time, and the disk may never get the room it asks for.
const HELD_FOR_SPACE: Duration = Duration::from_secs(20 * 60);
/// With nothing beside it the check starts at once, unless something other than space holds
/// it (a busy Xcode lock): then the others go on, and its clock begins anew.
const ALONE_WAITS: Duration = Duration::from_secs(90);

/// Who waits for space and whose turn it is.
#[derive(Default)]
struct SpaceQueue {
    /// Since when each queued check is short of space without a break.
    held: BTreeMap<String, Instant>,
    /// The check that goes alone, and since when nothing runs beside it.
    next: Option<(String, Option<Instant>)>,
}

#[derive(Debug, PartialEq)]
enum SpaceTurn {
    None,
    /// Only releases start until nothing runs.
    Drain(String),
    /// Of the ordinary checks only this one starts.
    Alone(String),
}

impl SpaceQueue {
    /// `short`: the checks in the queue that do not fit now; `queued`: is it in the queue.
    fn turn(
        &mut self,
        short: &[String],
        queued: impl Fn(&str) -> bool,
        idle: bool,
        now: Instant,
    ) -> SpaceTurn {
        self.held.retain(|check, _| short.contains(check));
        for check in short {
            self.held.entry(check.clone()).or_insert(now);
        }
        if self.next.as_ref().is_some_and(|(check, _)| !queued(check)) {
            self.next = None;
        }
        if self.next.is_none() {
            self.next = self
                .held
                .iter()
                .min_by_key(|(_, since)| **since)
                .filter(|(_, since)| now.duration_since(**since) >= HELD_FOR_SPACE)
                .map(|(check, _)| (check.clone(), None));
        }
        let Some((check, alone)) = &mut self.next else {
            return SpaceTurn::None;
        };
        if !idle {
            *alone = None;
            return SpaceTurn::Drain(check.clone());
        }
        if now.duration_since(*alone.get_or_insert(now)) < ALONE_WAITS {
            return SpaceTurn::Alone(check.clone());
        }
        self.held.remove(check);
        self.next = None;
        SpaceTurn::None
    }
}

/// What the free space leaves for new checks, by what they usually write (`growth`).
#[derive(Default)]
struct Room {
    /// Check -> free space it waits for (GiB).
    waiting: BTreeMap<String, f64>,
    /// Two of the checks that fit one by one would not fit together.
    one_at_a_time: bool,
    /// A check held too long is next: only releases start until nothing runs.
    drain: bool,
    /// Why, while such a check is in the queue.
    status: Option<String>,
}

impl Room {
    fn of(growth: &crate::growth::Growth, free: f64, floor: f64, running: &[String]) -> Room {
        let waiting = crate::growth::too_big(growth, free, floor, running);
        let size = |check: &str| crate::growth::largest(growth, check);
        let first = growth
            .keys()
            .filter(|check| !waiting.contains_key(*check))
            .max_by(|a, b| size(a).total_cmp(&size(b)));
        let one_at_a_time = first.is_some_and(|first| {
            let mut both = running.to_vec();
            both.push(first.clone());
            crate::growth::too_big(growth, free, floor, &both)
                .keys()
                .any(|check| check != first && !waiting.contains_key(check))
        });
        Room {
            waiting,
            one_at_a_time,
            drain: false,
            status: None,
        }
    }

    fn look(
        client: &mut Client,
        machine: &Machine,
        running: &[String],
        space: &mut SpaceQueue,
    ) -> Result<Room> {
        let Some(free) = crate::disk::free_bytes(&machine.cache) else {
            return Ok(Room::default());
        };
        let free = free as f64 / (1u64 << 30) as f64;
        let growth = crate::growth::load(&machine.cache);
        let mut room = Room::of(&growth, free, growth_floor_gib(), running);
        let mut checks: Vec<String> = room.waiting.keys().cloned().collect();
        checks.extend(space.next.iter().map(|(check, _)| check.clone()));
        let queued = if checks.is_empty() {
            Vec::new()
        } else {
            queued_here(client, machine, &checks)?
        };
        let short: Vec<String> = queued
            .iter()
            .filter(|check| room.waiting.contains_key(*check))
            .cloned()
            .collect();
        let is_queued = |check: &str| queued.iter().any(|one| one == check);
        let turn = space.turn(&short, is_queued, running.is_empty(), Instant::now());
        match &turn {
            SpaceTurn::None => {}
            SpaceTurn::Drain(_) => room.drain = true,
            SpaceTurn::Alone(check) => {
                room.waiting = others_queued(client, machine, check)?
                    .into_iter()
                    .map(|other| (other, 0.0))
                    .collect();
                room.one_at_a_time = true;
            }
        }
        if let SpaceTurn::Drain(check) | SpaceTurn::Alone(check) = turn {
            room.status = Some(format!(
                "{check} waited {} min for space and goes alone next ({free:.0} GiB free)",
                HELD_FOR_SPACE.as_secs() / 60
            ));
        } else if !short.is_empty() {
            let told: Vec<String> = short
                .iter()
                .map(|check| format!("{check} needs {:.1}", room.waiting[check]))
                .collect();
            room.status = Some(format!(
                "{free:.0} GiB free, not enough for what these checks write: {}",
                told.join(", ")
            ));
        }
        Ok(room)
    }

    /// Names for a filter's `decline` (`LIKE` patterns).
    fn names(&self) -> impl Iterator<Item = String> + '_ {
        self.waiting.keys().map(|check| {
            check
                .replace('\\', "\\\\")
                .replace('_', "\\_")
                .replace('%', "\\%")
        })
    }
}

/// Which of `checks` wait in the queue for a machine like this one.
fn queued_here(client: &mut Client, machine: &Machine, checks: &[String]) -> Result<Vec<String>> {
    let rows = client.query(
        &format!(
            "select distinct j.check_name from citrus.jobs j join citrus.runs r on r.id = j.run
             where j.state = 'queued' and r.state = 'open' and {CLAIM_FITS}
               and j.check_name = any($5) order by 1"
        ),
        &[
            &machine.labels,
            &machine.container,
            &machine.docker,
            &(machine.native || !machine.docker),
            &checks,
        ],
    )?;
    Ok(rows.iter().map(|row| row.get(0)).collect())
}

/// Every other check in the queue, but no name a release waits for as well.
fn others_queued(client: &mut Client, machine: &Machine, check: &str) -> Result<Vec<String>> {
    let rows = client.query(
        &format!(
            "select j.check_name from citrus.jobs j join citrus.runs r on r.id = j.run
             where j.state = 'queued' and r.state = 'open' and {CLAIM_FITS}
               and j.check_name <> $5
             group by 1 having max(r.priority) < $6"
        ),
        &[
            &machine.labels,
            &machine.container,
            &machine.docker,
            &(machine.native || !machine.docker),
            &check,
            &crate::lanes::RELEASE,
        ],
    )?;
    Ok(rows.iter().map(|row| row.get(0)).collect())
}

#[test]
fn two_builds_share_the_free_space() {
    let growth = crate::growth::known(&[("backend.db", &[4096]), ("userbot.db", &[2048])]);
    let room = |free, running: &[&str]| {
        let running: Vec<String> = running.iter().map(|check| (*check).to_owned()).collect();
        let room = Room::of(&growth, free, 14.0, &running);
        (
            room.names().collect::<Vec<_>>().join(" "),
            room.one_at_a_time,
        )
    };
    // One of the two fits: no pair to split.
    assert_eq!(room(17.0, &[]), ("backend.db".into(), false));
    // Either fits, both do not.
    assert_eq!(room(19.0, &[]), (String::new(), true));
    let beside = room(19.0, &["backend.db"]);
    assert_eq!(beside.0, "backend.db userbot.db");
    assert_eq!(room(30.0, &[]), (String::new(), false));
    // The only big check known is no pair with itself.
    let one = crate::growth::known(&[("backend.db", &[4096])]);
    assert!(!Room::of(&one, 21.0, 14.0, &[]).one_at_a_time);
    // A name is matched as it is.
    let odd = crate::growth::known(&[("a_b", &[4096])]);
    let names: Vec<String> = Room::of(&odd, 1.0, 14.0, &[]).names().collect();
    assert!(like_match(&names[0], "a_b") && !like_match(&names[0], "a-b"));
}

#[test]
fn a_check_held_for_space_is_not_held_for_ever() {
    let start = Instant::now();
    let at = |minutes: u64| start + Duration::from_secs(minutes * 60);
    let db = || "backend.db".to_owned();
    let short = [db()];
    let yes = |_: &str| true;
    let mut space = SpaceQueue::default();
    assert_eq!(space.turn(&short, yes, false, at(0)), SpaceTurn::None);
    // It fitted for a moment: the clock begins anew, nobody is held back for it.
    assert_eq!(space.turn(&[], yes, false, at(10)), SpaceTurn::None);
    assert_eq!(space.turn(&short, yes, false, at(11)), SpaceTurn::None);
    assert_eq!(space.turn(&short, yes, true, at(30)), SpaceTurn::None);
    // However long the running one takes, the turn stays, and then it is this check's.
    assert_eq!(
        space.turn(&short, yes, false, at(31)),
        SpaceTurn::Drain(db())
    );
    assert_eq!(space.turn(&[], yes, false, at(80)), SpaceTurn::Drain(db()));
    assert_eq!(space.turn(&[], yes, true, at(81)), SpaceTurn::Alone(db()));
    // Taken: the others go on.
    assert_eq!(space.turn(&[], |_| false, false, at(82)), SpaceTurn::None);
}

#[test]
fn a_check_something_else_holds_gives_its_turn_back() {
    let start = Instant::now();
    let at = |seconds: u64| start + Duration::from_secs(seconds);
    let short = ["build-ios".to_owned()];
    let mut space = SpaceQueue::default();
    let mut turn = |seconds| space.turn(&short, |_| true, true, at(seconds));
    assert_eq!(turn(0), SpaceTurn::None);
    assert_eq!(turn(1200), SpaceTurn::Alone("build-ios".into()));
    assert_eq!(turn(1290), SpaceTurn::None);
    assert_eq!(turn(1300), SpaceTurn::None);
    assert_eq!(turn(2400), SpaceTurn::None);
    assert_eq!(turn(2500), SpaceTurn::Alone("build-ios".into()));
}

#[test]
fn a_second_tree_needs_room_to_fill_it() {
    use crate::lanes::{MERGE_QUEUE, RELEASE};
    assert!(!another_tree(Some(27), 0));
    assert!(!another_tree(Some(27), MERGE_QUEUE));
    assert!(another_tree(Some(27), RELEASE));
    assert!(another_tree(Some(20), RELEASE));
    // The release gates of older requesters.
    assert!(another_tree(Some(27), 20));
    assert!(!another_tree(Some(19), RELEASE));
    assert!(another_tree(Some(28), 0));
    assert!(another_tree(None, 0));
}

/// Ordinary checks took the tree each time the lock was on its way.
#[test]
fn work_that_had_its_lock_and_no_tree_goes_before_ordinary_checks() {
    let start = Instant::now();
    let at = |minutes: u64| start + Duration::from_secs(60 * minutes);
    let mut turn = LockHandoff::default();
    assert!(!turn.owed(true, start));
    turn.ended(true, start);
    // Nothing is kept until the lock is asked for.
    assert!(!turn.owed(false, at(1)));
    assert!(turn.owed(true, at(1)));
    // A second miss does not prolong it; after that others go, and a later miss counts anew.
    turn.ended(true, at(10));
    assert!(turn.owed(true, at(19)));
    assert!(!turn.owed(true, at(20)));
    turn.ended(true, at(30));
    assert!(turn.owed(true, at(49)));
    turn.ended(false, at(49));
    assert!(!turn.owed(true, at(49)));
}

#[cfg(target_os = "macos")]
#[test]
fn a_batch_without_a_tree_is_not_followed_by_the_next_at_once() {
    let at = Instant::now();
    assert!(!no_tree_lately(None, at));
    assert!(no_tree_lately(Some(at), at + Duration::from_secs(59)));
    assert!(!no_tree_lately(Some(at), at + Duration::from_secs(60)));
}

/// Why the cache disk cannot take a batch now, if it cannot.
/// Once the disk is short it counts as short until it has a margin again
/// (2 GiB and 2% beyond the limits), so a trim that frees a little does not
/// flip the agent between "low" and "has room" every few seconds.
fn disk_short(dir: &Path, waiting: bool) -> Option<String> {
    let (free, total) = crate::disk::space(dir)?;
    disk_short_of(free, total, disk_floor_gib(), waiting)
}

/// The share rule (95% used) guards small disks only: on a 460 GiB Mac 5% is
/// 23 GiB and it stopped the pool at 28 GiB free, above its own floor (13.12).
fn disk_short_of(free: u64, total: u64, floor: f64, waiting: bool) -> Option<String> {
    let gib = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;
    let used = 1.0 - free as f64 / total.max(1) as f64;
    let (margin_gib, margin_used) = if waiting { (2.0, 0.02) } else { (0.0, 0.0) };
    let small = gib(total) < 200.0;
    (gib(free) < floor + margin_gib || (small && used > 0.95 - margin_used)).then(|| {
        // What it waits for: the margin counts from the first refusal on.
        let mut need = floor + 2.0;
        if small {
            need = need.max(gib(total) * 0.07);
        }
        format!(
            "disk low: {:.1} GiB free of {:.0} GiB ({:.0}% used); checks start again at {need:.0} GiB",
            gib(free),
            gib(total),
            used * 100.0
        )
    })
}

#[test]
fn the_used_share_guards_only_small_disks() {
    let gib = |n: u64| n << 30;
    // 13.12: 28 GiB free of 460, floor 22, waiting: not short.
    assert_eq!(disk_short_of(gib(28), gib(460), 22.0, true), None);
    assert!(disk_short_of(gib(23), gib(460), 22.0, true).is_some());
    // 24.12: at 17 GiB it said "needs 16" and went on waiting for 18.
    let said = disk_short_of(gib(17), gib(460), 16.0, true).unwrap();
    assert!(said.ends_with("start again at 18 GiB"), "{said}");
    // A 100 GiB disk at 96% used is short even above the floor.
    assert!(disk_short_of(gib(4), gib(100), 2.0, false).is_some());
}

/// Idle slot trees and their caches go first when the disk is short.
fn trim_caches(machine: &Machine) {
    if let Ok(repos) = std::fs::read_dir(machine.cache.join("slots")) {
        for repo in repos.flatten() {
            crate::slots::remove_idle_with_volumes(&repo.path(), 1);
        }
    }
}

/// A run open for 12 hours closes; its checks still queued end as `expired` with a
/// line in its log, not silently queued in a closed run. Time in which no agent could
/// take them does not count, two days at most (27.12: 25 checks expired behind a drained
/// pool, their owners were not told; 29.12: runs of the afternoon had two hours left after
/// a night of ten). `expires` holds a run open until a moment somebody set by hand.
fn expire_waiting(client: &mut Client) -> Result<()> {
    client.execute(
        "with looked as (
             select r.id, exists (select 1 from citrus.jobs j where j.run = r.id and j.state = 'queued'
               and not exists (select 1 from citrus.agents a
                 where a.state = 'ready' and a.seen > now() - interval '90 seconds'
                   and (j.requires <@ a.labels
                     or (a.container <> '{}' and j.requires <@ a.container)))) as shut
             from citrus.runs r where r.state = 'open')
         update citrus.runs r set
             shut_seconds = r.shut_seconds
               + coalesce(greatest(extract(epoch from now() - r.shut_at), 0), 0),
             shut_at = case when looked.shut then greatest(now(), r.shut_at) end
         from looked where looked.id = r.id and (looked.shut or r.shut_at is not null)",
        &[],
    )?;
    client.execute(
        "with closing as (
             update citrus.runs set state = 'closed', closed = now()
             where state = 'open' and (created < now() - interval '2 days'
               or (created + make_interval(secs => shut_seconds) < now() - interval '12 hours'
                 and coalesce(expires < now(), true)))
             returning id),
         expired as (
             update citrus.jobs j set state = 'done', result = 'expired', finished = now()
             from closing where j.run = closing.id and j.state = 'queued'
             returning j.run, j.check_name)
         insert into citrus.events (run, agent, line)
         select run, '', 'CITRUS_STAGE ' || check_name || ' expired: no agent took it in time'
         from expired",
        &[],
    )?;
    Ok(())
}

fn maintain(client: &mut Client, machine: &Machine) -> Result<()> {
    requeue_stale(client)?;
    remove_leftovers(&BTreeSet::new());
    expire_waiting(client)?;
    // An agent that stopped answering an hour ago is gone, not ready (kept for history).
    client.execute(
        "update citrus.agents set state = 'gone', running = 0
         where state = 'ready' and seen < now() - make_interval(secs => $1)",
        &[&(crate::sched::AGENT_GONE_SECONDS as f64)],
    )?;
    client.execute(
        "delete from citrus.runs where closed < now() - interval '7 days'",
        &[],
    )?;
    if machine.docker && cfg!(target_os = "macos") {
        crate::slots::evict_volume_under_pressure(
            &machine.cache.join("slots"),
            &home(),
            machine.cargo_target_min_free_gib.saturating_mul(1 << 30),
        );
    }
    // Slots nobody used for two weeks go with their build directories.
    if let Ok(repos) = std::fs::read_dir(machine.cache.join("slots")) {
        for repo in repos.flatten() {
            crate::slots::remove_idle_with_volumes(&repo.path(), crate::slots::IDLE_DAYS);
        }
    }
    let mut needed: BTreeSet<String> = client
        .query(
            "select distinct version from citrus.runs where state = 'open'",
            &[],
        )?
        .iter()
        .map(|row| row.get(0))
        .collect();
    needed.insert(VERSION.to_owned());
    for version in prune_binaries(&machine.cache.join("bin"), &needed, BINARY_IDLE) {
        eprintln!("citrus agent: removed Citrus {version}: no run used it for a week");
    }
    let work = machine.cache.join("work");
    let Ok(entries) = std::fs::read_dir(&work) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let id = entry.file_name().to_string_lossy().into_owned();
        let rows = client.query(
            "select repo from citrus.runs where id = $1 and state = 'open'",
            &[&id],
        )?;
        if !rows.is_empty() {
            continue;
        }
        // The run is over: remove its worktree from whichever mirror holds it.
        let repos = machine.cache.join("repos");
        if let Ok(mirrors) = std::fs::read_dir(&repos) {
            for mirror in mirrors.flatten() {
                let _ = Command::new("git")
                    .arg("-C")
                    .arg(mirror.path())
                    .args(["worktree", "remove", "--force"])
                    .arg(entry.path())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                let _ = Command::new("git")
                    .arg("-C")
                    .arg(mirror.path())
                    .args(["worktree", "prune"])
                    .status();
            }
        }
        let _ = std::fs::remove_dir_all(entry.path());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_busiest_processes_are_named_without_arguments() {
        let listing =
            "  501  310.5 swift-frontend\n 7 99.0 Google Chrome He\n  8 12.0 node\n 9 1.0 ps\n";
        assert_eq!(
            busiest(listing),
            "swift-frontend (pid 501) 310.5% CPU, Google Chrome He (pid 7) 99.0% CPU, node (pid 8) 12.0% CPU"
        );
    }

    #[test]
    fn idle_citrus_versions_go_except_the_last_two_and_the_needed() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path();
        let day = Duration::from_secs(24 * 3600);
        for (name, days) in [("aa", 9), ("bb", 10), ("cc", 11), ("dd", 12), ("ee", 13)] {
            std::fs::create_dir_all(bin.join(name).join("macos-aarch64/bin")).unwrap();
            std::fs::File::open(bin.join(name))
                .unwrap()
                .set_modified(std::time::SystemTime::now() - days * day)
                .unwrap();
        }
        std::fs::create_dir(bin.join(".ff-macos-aarch64-1")).unwrap();
        std::fs::write(bin.join(".aa-macos-aarch64.lock"), "").unwrap();
        let needed = BTreeSet::from(["dd".to_owned()]);
        assert_eq!(prune_binaries(bin, &needed, 14 * day), Vec::<String>::new());
        // A run takes `ee`: it is no longer the oldest.
        touch_binary(&bin.join("ee"));
        assert_eq!(prune_binaries(bin, &needed, 7 * day), vec!["bb", "cc"]);
        for name in [
            "aa",
            "dd",
            "ee",
            ".ff-macos-aarch64-1",
            ".aa-macos-aarch64.lock",
        ] {
            assert!(bin.join(name).exists(), "{name}");
        }
    }

    #[test]
    fn a_release_passes_every_hold() {
        let least = format!("r.priority < {}", crate::lanes::RELEASE);
        assert!(CLAIM_FITS.contains(&least) && UNDER_HOLD.contains(&least));
    }

    #[test]
    fn budget_claim_skips_a_peak_that_does_not_fit_and_prefers_macbook() {
        let Ok(url) = std::env::var("CITRUS_TEST_BUDGET_POOL") else {
            return;
        };
        let mut client = connect(&url).unwrap();
        client.batch_execute(
            "insert into citrus.agents (name, labels, slots) values ('macbook', array['native'], 3);
             insert into citrus.runs (id, repo, commit_sha, ref_name, version, priority)
                 values ('fixture', 'fixture', 'head', 'ref', 'version', 50);
             insert into citrus.jobs (run, check_name, requires, budget_class, resource_jobs)
                 values ('fixture', 'cargo.check', array['native'], 'light', 11),
                        ('fixture', 'docs.links', array['native'], 'tiny', null);"
        ).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let host = crate::resource_budget::Host::for_test(
            dir.path(),
            crate::resource_budget::Budget {
                ram_mib: 2048,
                cores: 2,
            },
            11,
        );
        let mut machine = Machine {
            name: "machome".into(),
            slots: 3,
            cpus: 11,
            share: 11,
            labels: vec!["native".into()],
            container: Vec::new(),
            native: true,
            docker: false,
            cache: dir.path().to_owned(),
            cargo_target_gib: 0,
            cargo_target_min_free_gib: 0,
            decline: Vec::new(),
        };
        let filter = ClaimFilter::default();
        assert!(
            claim_budgeted(&mut client, &machine, 0, false, &filter, &host)
                .unwrap()
                .is_none()
        );
        machine.name = "macbook".into();
        let (_, checks, reservation) =
            claim_budgeted(&mut client, &machine, 0, false, &filter, &host)
                .unwrap()
                .expect("MacBook should claim the small check");
        assert_eq!(checks, ["docs.links"]);
        assert!(reservation.is_some());
        assert!(
            claim_budgeted(&mut client, &machine, 0, false, &filter, &host)
                .unwrap()
                .is_none()
        );
        client.batch_execute("delete from citrus.runs where id = 'fixture'; delete from citrus.agents where name = 'macbook';").unwrap();
    }

    #[test]
    fn harness_drain_refuses_a_late_lock_handoff() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let (sender, receiver) = mpsc::channel();
        let mut handoff = LockHandoff {
            pending: Some((file.path().to_owned(), receiver)),
            ..Default::default()
        };
        handoff.cancel_pending();
        let lock = file.reopen().unwrap();
        flock(&lock, libc::LOCK_EX | libc::LOCK_NB).unwrap();
        assert!(sender.send(Ok(lock)).is_err());
        // A child another test just forked holds a copy of the lock until it
        // execs: give it a moment.
        let free = (0..50).any(|_| {
            let free = !held(file.path());
            if !free {
                std::thread::sleep(Duration::from_millis(20));
            }
            free
        });
        assert!(free);
        assert!(handoff.ready().is_none());
        assert!(handoff.released.is_some());
    }

    #[test]
    fn vm_stat_counts_free_and_reclaimable_pages() {
        let stats = "\
Mach Virtual Memory Statistics: (page size of 16384 bytes)
Pages free:                                     5760.
Pages active:                                 200000.
Pages inactive:                               187000.
Pages speculative:                              3000.
Pages wired down:                             155000.
Pages purgeable:                                 848.
";
        assert_eq!(vm_stat_available_gib(stats), Some(3));
        assert_eq!(
            vm_stat_available_gib(&stats.replace("848.", "847.")),
            Some(2)
        );
        assert_eq!(
            vm_stat_available_gib(&stats.replace("848.", "unknown")),
            None
        );
        assert_eq!(
            vm_stat_available_gib(stats.split("Pages purgeable:").next().unwrap()),
            None
        );
    }

    #[test]
    fn a_held_lock_requires_cpu_and_memory_headroom() {
        let headroom = LockedHeadroom {
            idle_cpus: 6,
            free_gib: 3,
        };
        assert!(headroom.allows(11, Some(4.0), Some(4)));
        assert!(headroom.allows(11, Some(5.0), Some(3)));
        assert!(!headroom.allows(11, Some(5.01), Some(4)));
        assert!(!headroom.allows(11, Some(10.0), Some(4)));
        assert!(!headroom.allows(11, Some(4.0), Some(2)));
        assert!(!headroom.allows(11, None, Some(4)));
        assert!(!headroom.allows(11, Some(4.0), None));
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn can_read_host_memory() {
        assert!(available_memory_gib().is_some());
    }

    fn words(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn lane_routing_only_recognizes_native_check_commands() {
        assert_eq!(
            native_check_tool(&words(&["cargo", "test", "--lib"])),
            Some("rust")
        );
        assert_eq!(
            native_check_tool(&words(&["cargo", "clippy"])),
            Some("rust")
        );
        assert_eq!(
            native_check_tool(&words(&["node", "--test", "check.mjs"])),
            Some("node")
        );
        assert_eq!(
            native_check_tool(&words(&["pnpm", "run", "test:unit"])),
            Some("pnpm")
        );
        assert_eq!(native_check_tool(&words(&["pnpm", "run", "deploy"])), None);
        assert_eq!(native_check_tool(&words(&["xcodebuild", "test"])), None);
    }

    #[test]
    fn a_pool_is_closed_only_while_every_agent_that_answers_is_drained() {
        let agents = |states: &[(&str, &str)]| -> Vec<ReleaseAgent> {
            states
                .iter()
                .map(|(name, state)| ReleaseAgent {
                    name: (*name).to_owned(),
                    state: (*state).to_owned(),
                    host: String::new(),
                    labels: Vec::new(),
                    container: Vec::new(),
                    decline: Vec::new(),
                })
                .collect()
        };
        let closed = |states| closed_by(&agents(states));
        assert!(closed(&[("home", "draining")]).unwrap().contains("home"));
        assert!(closed(&[("home", "draining"), ("laptop", "gone")]).is_some());
        assert_eq!(closed(&[("home", "draining"), ("laptop", "ready")]), None);
        assert_eq!(closed(&[("home", "gone")]), None);
        assert_eq!(closed(&[]), None);
    }

    #[test]
    fn a_drain_says_its_term_and_when_it_is_over() {
        let now = 1_798_592_400.0;
        let say = |until: Option<f64>, reason: &str| {
            Drain::new(until, reason.to_owned(), now).note("laptop", now)
        };
        assert_eq!(say(None, ""), None);
        assert_eq!(say(None, "a release").unwrap(), "drained · a release");
        let clock = crate::booking::clock(now + 3600.0);
        assert_eq!(
            say(Some(now + 3600.0), "the night").unwrap(),
            format!("drained until {clock} · the night")
        );
        let late = say(Some(now - 720.0), "").unwrap();
        assert!(late.contains("12 min overdue"), "{late}");
        assert!(late.contains("citrus pool resume laptop"), "{late}");
        // Another day is named.
        let far = say(Some(now + 172_800.0), "").unwrap();
        assert_eq!(far.matches('.').count(), 1, "{far}");
    }

    /// The hours of a closed pool do not expire a run, those of an open one do.
    #[test]
    fn a_run_expires_only_when_an_agent_could_have_taken_it() {
        let Ok(pool) = std::env::var("CITRUS_TEST_POOL") else {
            eprintln!("CITRUS_TEST_POOL is not set: pool tests skipped");
            return;
        };
        let mut client = connect(&pool).unwrap();
        // One transaction, never committed: the other tests do not see it.
        client.batch_execute("begin").unwrap();
        client
            .batch_execute(
                "insert into citrus.agents (name, state, labels) values
                   ('expiry-open', 'ready', '{expiry-open}'),
                   ('expiry-shut', 'draining', '{expiry-shut}');
                 insert into citrus.runs (id, repo, commit_sha, ref_name, version, created) values
                   ('expiry-open', 'r', 'c', 'n', 'v', now() - interval '13 hours'),
                   ('expiry-shut', 'r', 'c', 'n', 'v', now() - interval '13 hours'),
                   ('expiry-old', 'r', 'c', 'n', 'v', now() - interval '3 days');
                 insert into citrus.jobs (run, check_name, requires) values
                   ('expiry-open', 'lint', '{expiry-open}'),
                   ('expiry-shut', 'lint', '{expiry-shut}'),
                   ('expiry-old', 'lint', '{expiry-shut}');",
            )
            .unwrap();
        let states = |client: &mut Client| -> Vec<(String, String)> {
            client
                .query(
                    "select id, state from citrus.runs where id like 'expiry-%' order by id",
                    &[],
                )
                .unwrap()
                .iter()
                .map(|row| (row.get(0), row.get(1)))
                .collect()
        };
        let is = |old: &str, open: &str, shut: &str| {
            [
                ("expiry-old", old),
                ("expiry-open", open),
                ("expiry-shut", shut),
            ]
            .map(|(id, state)| (id.to_owned(), state.to_owned()))
            .to_vec()
        };
        let shut = |client: &mut Client| -> (f64, bool) {
            let row = client
                .query_one(
                    "select shut_seconds, shut_at is not null from citrus.runs where id = 'expiry-shut'",
                    &[],
                )
                .unwrap();
            (row.get(0), row.get(1))
        };
        // The clock of one transaction stands still: the last look is moved back instead.
        let looked = |client: &mut Client, ago: &str| {
            client
                .batch_execute(&format!(
                    "update citrus.runs set shut_at = now() - interval '{ago}' where id = 'expiry-shut'"
                ))
                .unwrap();
        };
        let agent = |client: &mut Client, state: &str| {
            client
                .batch_execute(&format!(
                    "update citrus.agents set state = '{state}' where name = 'expiry-shut'"
                ))
                .unwrap();
        };
        // The last look at a closed pool was ten hours ago: three hours of thirteen count.
        looked(&mut client, "10 hours");
        expire_waiting(&mut client).unwrap();
        assert_eq!(states(&mut client), is("closed", "closed", "open"));
        assert_eq!(shut(&mut client), (36_000.0, true));
        expire_waiting(&mut client).unwrap();
        assert_eq!(
            shut(&mut client),
            (36_000.0, true),
            "a second look adds nothing"
        );
        // Opened again: the time up to now counts as closed, then no more.
        looked(&mut client, "1 minute");
        agent(&mut client, "ready");
        expire_waiting(&mut client).unwrap();
        assert_eq!(shut(&mut client), (36_060.0, false));
        expire_waiting(&mut client).unwrap();
        assert_eq!(shut(&mut client), (36_060.0, false));
        assert_eq!(states(&mut client), is("closed", "closed", "open"));
        // 12 hours in an open pool end it, unless somebody asked to keep it.
        client
            .batch_execute(
                "update citrus.runs set created = now() - interval '23 hours',
                   expires = now() + interval '1 hour' where id = 'expiry-shut'",
            )
            .unwrap();
        expire_waiting(&mut client).unwrap();
        assert_eq!(states(&mut client), is("closed", "closed", "open"));
        client
            .batch_execute(
                "update citrus.runs set expires = now() - interval '1 minute' where id = 'expiry-shut'",
            )
            .unwrap();
        expire_waiting(&mut client).unwrap();
        assert_eq!(states(&mut client), is("closed", "closed", "closed"));
        client.batch_execute("rollback").unwrap();
    }

    /// A check goes to the pool only when some live agent can take it, natively or in the run's
    /// image; the others (a fork's macOS build beside a Linux-only pool) are named.
    #[test]
    fn unservable_checks_are_those_no_live_agent_fits() {
        let linux = (
            words(&["builder", "docker", "linux", "web", "x86_64"]),
            words(&["linux", "x86_64"]),
            Vec::new(),
        );
        let checks = vec![
            ("lint".to_owned(), Vec::new()),
            ("web".to_owned(), words(&["web"])),
            ("ios".to_owned(), words(&["macos"])),
            ("both".to_owned(), words(&["linux", "macos"])),
        ];
        assert_eq!(
            unservable(&checks, std::slice::from_ref(&linux)),
            vec!["ios", "both"]
        );
        let mac = (words(&["aarch64", "mac", "macos"]), Vec::new(), Vec::new());
        assert_eq!(unservable(&checks, &[linux.clone(), mac]), vec!["both"]);
        // A check every agent declines has no executor (13.12: build-linux
        // waited 7 h behind machome's `%linux%`): it is named, not queued.
        let declining = (
            words(&["aarch64", "docker", "mac", "macos", "web"]),
            Vec::new(),
            words(&["%android%", "%linux%", "build-linux"]),
        );
        let linux_build = vec![
            ("build-linux".to_owned(), Vec::new()),
            ("lint".to_owned(), Vec::new()),
        ];
        assert_eq!(
            unservable(&linux_build, std::slice::from_ref(&declining)),
            vec!["build-linux"]
        );
        assert!(
            like_match("%linux%", "build_linux")
                && like_match("a_c", "abc")
                && !like_match("a_c", "ac")
        );
        // No live agent: nothing can be taken.
        assert_eq!(unservable(&checks, &[]), vec!["lint", "web", "ios", "both"]);
        // Container labels count only for an agent that runs images.
        assert!(agent_fits(
            &words(&["linux"]),
            &words(&["macos"]),
            &words(&["linux"])
        ));
        assert!(!agent_fits(&words(&["linux"]), &words(&["macos"]), &[]));
        assert!(agent_fits(&[], &[], &[]));
    }

    /// The pool keys a build by the commit and platform its bytes carry; a
    /// build stored under another key is refused.
    #[test]
    fn a_build_matches_its_key_or_is_refused() {
        let commit = "241cb0b7feec0ca6f4ac82f3070e357c30afbb88";
        let mut elf = vec![0x7f, b'E', b'L', b'F', 2, 1, 1, 0];
        elf.resize(64, 0);
        elf[18] = 0x3e;
        elf.extend_from_slice(format!("citrus 0.3.0 ({commit}) ").as_bytes());
        assert_eq!(binary_platform(&elf).as_deref(), Some("linux-x86_64"));
        assert!(check_binary(&elf, commit, "linux-x86_64").is_ok());
        let wrong = check_binary(
            &elf,
            "cf1d1dfef1657e3f01b594704854b05147701f22",
            "linux-x86_64",
        );
        assert!(wrong.unwrap_err().to_string().contains(commit));
        assert!(check_binary(&elf, commit, "macos-aarch64").is_err());
        let mut macho = vec![0xcf, 0xfa, 0xed, 0xfe, 0x0c, 0, 0, 0x01];
        macho.extend_from_slice(format!("x 0.3.0 ({commit})").as_bytes());
        assert_eq!(binary_platform(&macho).as_deref(), Some("macos-aarch64"));
        assert!(check_binary(b"no version here", commit, "linux-x86_64").is_err());
        // Twice the same version (as real builds hold it): fine; a second,
        // other version: not that build.
        let mut twice = elf.clone();
        twice.extend_from_slice(format!(" 0.3.0 ({commit})").as_bytes());
        assert!(check_binary(&twice, commit, "linux-x86_64").is_ok());
        let mut mixed = elf.clone();
        mixed.extend_from_slice(b" 0.3.0 (");
        mixed.extend_from_slice(b"cf1d1dfef1657e3f01b594704854b05147701f22");
        mixed.extend_from_slice(b")");
        assert!(check_binary(&mixed, commit, "linux-x86_64").is_err());
    }

    /// A real executable (this test binary): its header gives this platform
    /// and its version text is found among its bytes (a clean build only:
    /// elsewhere it has no commit). The test harness does not link the CLI's
    /// `--version`, so the text is kept here; the citrus binary itself is
    /// checked by the CLI test `the_binary_carries_its_version_once`.
    #[test]
    fn this_build_carries_its_own_key() {
        let commit = env!("CITRUS_COMMIT");
        if commit.len() != 40 {
            return;
        }
        let text = std::hint::black_box(concat!(
            env!("CARGO_PKG_VERSION"),
            " (",
            env!("CITRUS_COMMIT"),
            ")"
        ));
        assert!(text.ends_with(&format!("({commit})")));
        let bytes = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let platform = format!("{}-{}", os_label(), arch());
        check_binary(&bytes, commit, &platform).unwrap();
    }

    /// A build that would hand `--version` over (to a pin, or to the
    /// executor's CITRUS_BIN) still reports its own commit to `publish`.
    #[test]
    fn a_build_reports_its_own_version_not_the_one_it_hands_over_to() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("citrus");
        // Put together at run time: a version-shaped literal would sit in
        // this test binary's bytes, which `this_build_carries_its_own_key` reads.
        let say = |commit: &str| format!("echo 'citrus 0.3.0 ({commit})'");
        std::fs::write(
            &file,
            format!(
                "#!/bin/sh\nif [ -n \"$CITRUS_BIN\" ] || [ -z \"$CITRUS_NO_PIN\" ]; then\n{}\nelse\n{}\nfi\n",
                say("cf1d1dfef1657e3f01b594704854b05147701f22"),
                say("241cb0b7feec0ca6f4ac82f3070e357c30afbb88")
            ),
        )
        .unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            own_version(&file)
                .unwrap()
                .contains("241cb0b7feec0ca6f4ac82f3070e357c30afbb88")
        );
    }

    #[test]
    fn damaged_slot_checkout_is_recreated_under_its_lock() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        std::fs::create_dir(&source).unwrap();
        git_at(&source, &["init", "-q"]).unwrap();
        std::fs::write(source.join("input"), "source").unwrap();
        git_at(&source, &["add", "input"]).unwrap();
        git_at(
            &source,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "input",
            ],
        )
        .unwrap();
        let commit = git_at(&source, &["rev-parse", "HEAD"]).unwrap();
        let slot = crate::slots::claim(&dir.path().join("slots"), 1, "check").unwrap();
        let tree = slot.tree();
        checkout_tree(&source.join(".git"), &tree, &commit).unwrap();
        std::fs::write(tree.join(".git"), "gitdir: missing").unwrap();
        std::fs::remove_file(tree.join("input")).unwrap();
        checkout_tree(&source.join(".git"), &tree, &commit).unwrap();
        assert_eq!(
            std::fs::read_to_string(tree.join("input")).unwrap(),
            "source"
        );
        assert!(crate::slots::hold(slot.dir()).unwrap().is_none());
    }

    #[test]
    fn prepare_runs_before_the_executor_in_one_shell() {
        let argv = with_prepare(
            &["python3".into(), "scripts/prep it.py".into()],
            "/bin/citrus",
            &["run".into(), "a".into()],
        );
        assert_eq!(
            argv,
            [
                "sh",
                "-c",
                "python3 'scripts/prep it.py' && exec \"$@\"",
                "citrus-prepare",
                "/bin/citrus",
                "run",
                "a"
            ]
        );
        assert_eq!(
            with_prepare(&[], "/bin/citrus", &["run".into()]),
            ["/bin/citrus", "run"]
        );
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }

    #[test]
    fn a_prepare_command_named_citrus_runs_the_runs_own_executor() {
        let argv = with_prepare(
            &["citrus".into(), "ports".into(), "a.env".into()],
            "/opt/citrus-1",
            &["run".into()],
        );
        assert_eq!(argv[2], "/opt/citrus-1 ports a.env && exec \"$@\"");
    }

    /// Files the pool overlays are not untracked inputs of the run; a tracked one stays listed.
    #[test]
    fn overlaid_machine_files_are_excluded_from_the_tree_files() {
        let root = tempfile::tempdir().unwrap();
        let tree = root.path().join("tree");
        let files = root.path().join("files");
        std::fs::create_dir_all(&tree).unwrap();
        git_at(&tree, &["init", "-q"]).unwrap();
        std::fs::write(tree.join("tracked.txt"), "repo").unwrap();
        std::fs::write(tree.join("own-untracked.txt"), "x").unwrap();
        git_at(&tree, &["add", "tracked.txt"]).unwrap();
        std::fs::create_dir_all(files.join("store/abc[1]")).unwrap();
        std::fs::write(files.join("store/abc[1]/lib.a"), "bin").unwrap();
        std::fs::write(files.join("tracked.txt"), "machine").unwrap();
        for _ in 0..2 {
            overlay(&files, &tree).unwrap();
            exclude_overlaid(&files, &tree).unwrap();
        }
        let listed = git_at(
            &tree,
            &["ls-files", "--cached", "--others", "--exclude-standard"],
        )
        .unwrap();
        let listed: Vec<&str> = listed.lines().collect();
        assert_eq!(listed, ["own-untracked.txt", "tracked.txt"]);
        let exclude = std::fs::read_to_string(tree.join(".git/info/exclude")).unwrap();
        assert_eq!(exclude.matches(OVERLAY_BEGIN).count(), 1);
        std::fs::remove_dir_all(files.join("store")).unwrap();
        exclude_overlaid(&files, &tree).unwrap();
        let exclude = std::fs::read_to_string(tree.join(".git/info/exclude")).unwrap();
        assert!(exclude.contains("/tracked.txt") && !exclude.contains("lib.a"));
    }

    #[test]
    fn machine_files_are_found_by_the_repository_name() {
        assert!(machine_files("https://github.com/o/garvis-app.git").ends_with("garvis-app"));
        assert!(machine_files("git@github.com:o/garvis-app").ends_with("garvis-app"));
    }

    #[test]
    fn a_held_lock_is_seen_and_a_free_one_is_not() {
        use std::os::fd::AsRawFd;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("release.lock");
        assert!(!held(&path), "a missing file is free");
        let holder = std::fs::File::create(&path).unwrap();
        assert!(!held(&path));
        // SAFETY: flock on a descriptor the test owns.
        unsafe { libc::flock(holder.as_raw_fd(), libc::LOCK_EX) };
        assert!(held(&path));
        // SAFETY: as above.
        unsafe { libc::flock(holder.as_raw_fd(), libc::LOCK_UN) };
        assert!(!held(&path));
    }

    #[test]
    fn reads_the_version_a_binary_carries() {
        let commit = "48a229ceaefd4985c50990b14116b6d856af0985";
        let bytes = format!("\0\0junk (0123)\0tool 0.3.0 ({commit})\0more").into_bytes();
        assert_eq!(embedded_version(&bytes), Some(format!("0.3.0 ({commit})")));
        assert_eq!(embedded_version(b"no version here"), None);
    }

    #[test]
    fn finds_the_run_and_batch_a_container_belongs_to() {
        assert_eq!(
            pool_names("garvis-r-20261115-194315-cc50-1a2b3c-4"),
            Some((
                "r-20261115-194315-cc50".into(),
                Some("r-20261115-194315-cc50-1a2b3c-4".into())
            ))
        );
        assert_eq!(
            pool_names("citrus-r-20261115-194315-cc50-9f8e7d6c"),
            Some(("r-20261115-194315-cc50".into(), None))
        );
        assert_eq!(pool_names("garvis-test"), None);
        assert_eq!(pool_names("postgres"), None);
    }

    #[test]
    fn the_pool_password_is_in_a_private_file_not_in_argv() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().join("tmp");
        let url = "postgres://citrus:s3cret@pool.example:5432/citrus?sslmode=require";
        let env = vec![
            ("CITRUS_AGENT_POOL".to_owned(), url.to_owned()),
            ("CITRUS_STATE".to_owned(), url.to_owned()),
            ("CITRUS_POOL_RUN".to_owned(), "r-1".to_owned()),
        ];
        let mut command = Command::new("docker");
        command.args(["run", "--rm"]);
        let envfile = EnvFile::pass(&mut command, &tmp, "citrus-r-1-abc", &env).unwrap();
        command.arg("image");
        let argv: Vec<String> = std::iter::once(command.get_program())
            .chain(command.get_args())
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(argv.iter().all(|arg| !arg.contains("s3cret")), "{argv:?}");
        assert!(!argv.iter().any(|arg| arg == "-e"), "{argv:?}");
        assert!(
            argv.windows(2)
                .any(|pair| pair[0] == "--env-file" && pair[1] == envfile.path.to_string_lossy())
        );
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&envfile.path), 0o600);
        assert_eq!(mode(&tmp), 0o700);
        assert_eq!(
            std::fs::read_to_string(&envfile.path).unwrap(),
            format!("CITRUS_AGENT_POOL={url}\nCITRUS_STATE={url}\nCITRUS_POOL_RUN=r-1\n")
        );
        // Until the container exists the client may still read it.
        assert!(!envfile.read());
        std::fs::write(&envfile.cidfile, "0123abcd").unwrap();
        assert!(envfile.read());
        let (path, cidfile) = (envfile.path.clone(), envfile.cidfile.clone());
        drop(envfile);
        assert!(!path.exists() && !cidfile.exists());
        // A file a killed agent left is replaced, and a value that cannot be
        // written fails before anything is started.
        std::fs::write(&path, "old").unwrap();
        let again = EnvFile::pass(&mut Command::new("docker"), &tmp, "citrus-r-1-abc", &env);
        assert!(again.is_ok());
        drop(again);
        assert!(!path.exists());
        let bad = vec![("A".to_owned(), "two\nlines".to_owned())];
        assert!(EnvFile::pass(&mut Command::new("docker"), &tmp, "x", &bad).is_err());
        assert!(!tmp.join("x.env").exists());
    }

    /// The agent dies (or lets go of the slot) while the Docker client of its
    /// batch still runs: the client holds the slot's lock until it ends, so a
    /// cache trim cannot take the slot under the container.
    #[test]
    fn the_docker_client_keeps_the_slot_claimed_after_the_agent_let_go() {
        let dir = tempfile::tempdir().unwrap();
        let slot = crate::slots::claim(dir.path(), 1, "a").unwrap();
        let mut client = Command::new("sleep");
        client.arg("30");
        inherit_fd(&mut client, slot.lock_fd());
        let mut client = client.spawn().unwrap();
        // A child without it does not hold the slot.
        let mut other = Command::new("sleep").arg("30").spawn().unwrap();
        drop(slot);
        assert!(
            crate::slots::hold(&dir.path().join("0")).unwrap().is_none(),
            "the client still holds the slot"
        );
        client.kill().unwrap();
        client.wait().unwrap();
        // Another test's child may hold a copy of every descriptor for the
        // moment between its fork and exec.
        let free = (0..100).any(|_| {
            let free = crate::slots::hold(&dir.path().join("0")).unwrap().is_some();
            if !free {
                std::thread::sleep(Duration::from_millis(20));
            }
            free
        });
        assert!(free, "the slot is free once the client is gone");
        other.kill().unwrap();
        other.wait().unwrap();
    }

    /// An error of the agent half way through a batch (a lost connection to
    /// the pool) used to leave the executor running while the slot was given
    /// back: the executor goes first now.
    #[test]
    fn a_dropped_executor_is_stopped_before_its_slot_is_free() {
        let dir = tempfile::tempdir().unwrap();
        let slot = crate::slots::claim(dir.path(), 1, "a").unwrap();
        let child = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id() as libc::pid_t;
        let executor = Executor {
            child,
            container: None,
            batch: "r-20261128-192848-b9e2-000000-1".into(),
            ended: false,
            local: None,
        };
        // Dropped in the order `execute` declares them: executor, then slot.
        drop(executor);
        // SAFETY: signal 0 only asks whether the process exists.
        assert_ne!(unsafe { libc::kill(pid, 0) }, 0, "the executor is gone");
        drop(slot);
    }

    /// Killing a native executor cancels the local run it started: that run's
    /// worker lives in a session of its own and kept a cancelled pool run's
    /// build (and the lane it held) going.
    #[test]
    fn a_killed_native_executor_cancels_its_local_run() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("citrus");
        let said = dir.path().join("said");
        std::fs::write(
            &exe,
            format!(
                "#!/bin/sh\necho \"$@ $CITRUS_STATE_SCHEMA\" > {}\n",
                said.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&exe, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let mut executor = Executor {
            child: Command::new("sleep").arg("30").spawn().unwrap(),
            container: None,
            batch: "r-20261201-000000-0000-000000-1".into(),
            ended: false,
            local: Some(LocalRun {
                exe,
                tree: dir.path().to_path_buf(),
                env: vec![("CITRUS_STATE_SCHEMA".into(), "batch_x".into())],
                id: local_run_id(
                    "citrus: r-20261201-002756-f0b0 local — Ctrl-C leaves it running; `citrus wait r-20261201-002756-f0b0` to follow",
                ),
            }),
        };
        executor.kill();
        drop(executor);
        assert_eq!(
            std::fs::read_to_string(&said).unwrap().trim(),
            "cancel r-20261201-002756-f0b0 batch_x"
        );
    }

    #[test]
    fn the_local_run_is_named_by_the_executors_first_line() {
        assert_eq!(
            local_run_id("citrus: r-20261201-002756-f0b0 local — Ctrl-C leaves it running"),
            Some("r-20261201-002756-f0b0".into())
        );
        assert_eq!(
            local_run_id("citrus: r-20261201-002756-f0b0 remote — …"),
            None
        );
        assert_eq!(local_run_id("CITRUS_STAGE citrus: r-1 local"), None);
    }

    /// A warm build of 2 min whose cold pass took 80 min is not hung at 25
    /// min, nor at 100; at 121 it is. A check with only warm passes is hung
    /// past the floor of 30 min; a lane's time limit holds it off longer.
    #[test]
    fn the_hung_limit_counts_the_longest_pass_and_the_lane() {
        let minutes = |value: f64| value * 60.0;
        let cold = hung_limit(minutes(2.0), minutes(80.0), 0, 1.0);
        assert_eq!(cold, minutes(120.0));
        assert_eq!(
            hung_limit(minutes(2.0), minutes(3.0), 0, 1.0),
            minutes(30.0)
        );
        assert_eq!(
            hung_limit(minutes(10.0), minutes(12.0), 0, 1.0),
            minutes(40.0)
        );
        assert_eq!(
            hung_limit(minutes(2.0), minutes(3.0), 5400, 1.0),
            minutes(95.0)
        );
        assert_eq!(
            hung_limit(minutes(30.0), minutes(30.0), 0, 1.0),
            minutes(120.0)
        );
    }

    /// Time waiting for a lane is not running time.
    #[test]
    fn a_clock_does_not_run_while_its_check_waits() {
        let mut clock = Clock::begin();
        clock.tick(true);
        clock.since = Some(Instant::now() - Duration::from_secs(1800));
        clock.tick(false);
        assert!(clock.ran < 1.0, "{}", clock.ran);
        assert!(clock.waited >= 1800.0, "{}", clock.waited);
        clock.since = Some(Instant::now() - Duration::from_secs(60));
        clock.tick(false);
        assert!(clock.ran >= 60.0 && clock.ran < 61.0, "{}", clock.ran);
    }

    #[test]
    fn redacts_the_password_only() {
        assert_eq!(
            redact("postgres://citrus:s3cret@pool.example:5432/citrus?sslmode=require"),
            "postgres://citrus:***@pool.example:5432/citrus?sslmode=require"
        );
        assert_eq!(
            redact("postgres://pool.example/citrus"),
            "postgres://pool.example/citrus"
        );
    }
}
