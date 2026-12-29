//! Native pool jobs. The trusted parent owns TLS and input validation.
//! Only the sandbox sees the pinned executor and an ephemeral local database.
use super::*;
use sha2::{Digest, Sha256};
use std::io::{Read, Seek, Write};
use std::os::unix::fs::PermissionsExt;

#[derive(serde::Deserialize)]
struct Native {
    ticket: String,
    pack: String,
    /// The snapshot `pack` is a difference from; none when `pack` is whole.
    #[serde(default)]
    base: Option<String>,
    exe: String,
    head: String,
    pin: String,
    target: String,
    profile: String,
}

// 23.12: four lanes while the owner is away, three beside the owner. The first
// three keep three jobs during a 13 -> 8 transition, so only the last one stops.
// Only the last lane receives the remainder. No running task can gain threads.
#[derive(Clone, Copy)]
pub(super) struct Slot {
    pub(super) index: i32,
    pub(super) limit: i32,
    pub(super) share: i32,
}

impl Slot {
    pub(super) fn capacity(self, raw: i32) -> (i32, i32) {
        let total = if raw > self.share { 8 } else { raw };
        let slots = match total {
            0 => 0,
            1..=6 => 1,
            8 => 3,
            _ => MAX_SLOTS,
        };
        let configured = match total {
            13 => setting("CITRUS_IDLE_SLOTS", MAX_SLOTS),
            8 => setting("CITRUS_ACTIVE_SLOTS", 3),
            _ => slots,
        };
        (total, slots.min(self.limit).min(configured))
    }
    fn budget(self, raw: i32) -> i32 {
        let (total, slots) = self.capacity(raw);
        if self.index >= slots {
            return 0;
        }
        let total = match total {
            13 => setting("CITRUS_IDLE_JOBS", 13),
            8 => setting("CITRUS_ACTIVE_JOBS", 9),
            _ => total,
        };
        // Distribute the remainder starting with the last slot.
        total / slots + i32::from(self.index >= slots - total % slots)
    }
    pub(super) fn sample(self, group: u32) -> Option<i32> {
        probe(group).map(|p| self.budget(p))
    }
}

pub(super) const MAX_SLOTS: i32 = 4;

fn setting(name: &str, maximum: i32) -> i32 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse::<i32>().ok())
        .filter(|&n| n > 0 && n <= maximum)
        .unwrap_or(maximum)
}

static DRAIN: AtomicBool = AtomicBool::new(false);

pub(super) fn draining() -> bool {
    DRAIN.load(Ordering::SeqCst)
}

pub(super) fn serve(url: &str, share: i32, limit: i32, tools: &Path) -> Result<i32> {
    let runtime_enabled = root()?.join("runtime-enabled").is_file();
    // Docker Desktop lent by the owner replaces the Lima VM when its relay is installed.
    let desktop = Path::new(super::relay::DIR).join("owner").is_file();
    // A VM has the parent's full admission budget and is never run with a
    // native check. The guard extends through claiming and returning a lease.
    let admission = std::sync::RwLock::new(());
    #[cfg(target_os = "macos")]
    if let Err(error) = leftovers::of_an_earlier_broker(Path::new(&std::env::var("HOME")?)) {
        log(&format!(
            "jobs of an earlier broker not looked for: {error:#}"
        ));
    }
    // Nobody waits for it: with the network gone it may hang in a read for
    // hours, and a broker that drains for its update must still end.
    #[cfg(target_os = "macos")]
    {
        let url = url.to_owned();
        std::thread::spawn(move || {
            let mut busy = leftovers::Busy::default();
            while !STOP.load(Ordering::SeqCst) && !DRAIN.load(Ordering::SeqCst) {
                // Without the pool there is nobody to tell; the slots log that.
                let _ = tell_condition(&url, &busy.look());
                std::thread::sleep(Duration::from_secs(60));
            }
        });
    }
    std::thread::scope(|scope| {
        if runtime_enabled || desktop {
            scope.spawn(|| {
                let mut next_stage = Instant::now();
                let mut next_job = Instant::now();
                while !STOP.load(Ordering::SeqCst) && !DRAIN.load(Ordering::SeqCst) {
                    if let Some(raw @ (4 | 6 | 8 | 13)) = probe(0)
                        && let Ok(_exclusive) = admission.try_write()
                    {
                        let lent = desktop && Path::new(super::relay::SOCKET).exists();
                        if !lent && runtime_enabled && Instant::now() >= next_stage {
                            if let Err(error) =
                                runtime::stage_and_test(url, raw, || runtime::runtime_eligible(raw))
                            {
                                log(&format!("runtime staging aborted: {error:#}"));
                            }
                            next_stage = Instant::now() + Duration::from_secs(120);
                        }
                        if Instant::now() >= next_job {
                            // Lent Docker Desktop jobs run in the ordinary slots below.
                            if !lent && let Err(error) = runtime::run_job(url, raw, share, limit) {
                                log(&format!("runtime job aborted: {error:#}"));
                            }
                            next_job = Instant::now() + Duration::from_secs(20);
                        }
                    }
                    std::thread::sleep(Duration::from_secs(2));
                }
            });
        }
        let admission = &admission;
        for index in 0..limit {
            scope.spawn(move || {
                let slot = Slot {
                    index,
                    limit,
                    share,
                };
                while !STOP.load(Ordering::SeqCst) && !DRAIN.load(Ordering::SeqCst) {
                    if let Ok(_shared) = admission.try_read()
                        && let Some(raw) = probe(0)
                        && (index == 0 || slot.budget(raw) > 0)
                        && poll(url, raw, tools, slot).is_err()
                    {
                        log(&format!(
                            "slot {index}: pool connection, poll or report failed; retrying"
                        ));
                    }
                    // The same slot also takes a Docker Desktop job when it is lent.
                    if desktop
                        && Path::new(super::relay::SOCKET).exists()
                        && let Ok(_shared) = admission.try_read()
                        && let Some(raw) = probe(0)
                        && slot.budget(raw) > 0
                        && let Err(error) = runtime::run_desktop_job(url, raw, slot)
                    {
                        log(&format!("slot {index}: docker job aborted: {error:#}"));
                    }
                    for _ in 0..5 {
                        if STOP.load(Ordering::SeqCst) {
                            break;
                        }
                        std::thread::sleep(Duration::from_secs(1));
                    }
                }
            });
        }
    });
    log("stop requested");
    Ok(0)
}

/// Why the broker takes no work, and what the service account runs. A pool
/// without `condition.sql` is not told.
#[cfg(target_os = "macos")]
fn tell_condition(url: &str, processes: &serde_json::Value) -> Result<()> {
    let state = LAST.lock().map_or(String::new(), |last| last.0.clone());
    if state.is_empty() {
        return Ok(());
    }
    let mut c = pool::borrowed_connection(url)?;
    let known = "select to_regprocedure('borrowed.report_condition(text,jsonb)') is not null";
    if c.query_one(known, &[])?.get(0) {
        c.execute(
            "select borrowed.report_condition($1,$2)",
            &[&state, processes],
        )?;
    }
    Ok(())
}

pub(super) fn blob(
    c: &mut Client,
    job: &Job,
    digest: &str,
    dest: &Path,
    eligible: impl Fn() -> bool,
    start: Instant,
    lane: Slot,
) -> Result<()> {
    ensure!(
        digest.len() == 64 && digest.bytes().all(|x| x.is_ascii_hexdigit()),
        "bad digest"
    );
    // Keep only the last snapshot and executor. The sandbox cannot change
    // either. Verify each reuse before linking it into the new ticket.
    let cache = dest.parent().and_then(Path::parent).context("cache")?;
    let shared = dest.file_name().is_some_and(|name| name == "base.pack");
    let slot = cache.join(match dest.file_name().and_then(std::ffi::OsStr::to_str) {
        Some("citrus") => "last-pin",
        Some("base.pack") => BASES_DIR,
        Some("tree.pack") => "last-pack",
        Some("assets.tar") => "last-assets",
        _ => anyhow::bail!("unexpected borrowed input"),
    });
    // A different slot can be downloading another commit. Keep its verified
    // inode separate from ours until all hard links in that workspace are gone.
    // The shared snapshot is named by its digest and serves every lane.
    let slot = if shared {
        fs::create_dir_all(&slot)?;
        slot.join(digest)
    } else {
        slot.with_extension(lane.index.to_string())
    };
    if let Ok(mut old) = fs::File::open(&slot) {
        let mut hash = Sha256::new();
        let mut buf = [0u8; 65536];
        loop {
            let n = std::io::Read::read(&mut old, &mut buf)?;
            if n == 0 {
                break;
            }
            hash.update(&buf[..n]);
        }
        if hex::encode(hash.finalize()) == digest {
            match fs::hard_link(&slot, dest) {
                Ok(()) => {
                    if shared {
                        old.set_modified(std::time::SystemTime::now())?;
                    }
                    return Ok(());
                }
                // Another lane dropped this shared snapshot meanwhile: fetch it again.
                Err(e) if shared && e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        } else {
            drop_shared(&slot)?;
        }
    }
    let mut sha = Sha256::new();
    let mut f = fs::File::create_new(dest)?;
    let mut beat = Instant::now();
    for n in 0..1024i32 {
        if beat.elapsed().as_millis() > 750 {
            ensure!(eligible() && report(c, job, "beat", start)?, "lease lost");
            beat = Instant::now();
        }
        let row = c.query_one(
            "select borrowed.part($1,$2,$3)",
            &[&job.ticket, &digest, &n],
        )?;
        let Some(bytes) = row.get::<_, Option<Vec<u8>>>(0) else {
            break;
        };
        sha.update(&bytes);
        f.write_all(&bytes)?;
    }
    ensure!(hex::encode(sha.finalize()) == digest, "partial pool input");
    match fs::hard_link(dest, slot) {
        // Another lane fetched the same shared snapshot meanwhile.
        Err(e) if shared && e.kind() == std::io::ErrorKind::AlreadyExists => {}
        other => other?,
    }
    if shared {
        prune_bases(&cache.join(BASES_DIR))?;
    }
    Ok(())
}

/// Every start of the agent clears `cache/.tmp*`, so nothing is left behind by a rollback
/// to a broker that knows no shared snapshots; the price is one more download.
const BASES_DIR: &str = ".tmp-bases";
/// The most the shared snapshots take on the laptop: this many, and this many bytes.
const BASES: usize = 3;
const BASE_BYTES: u64 = 600 << 20;

/// Keep the shared snapshots used last: Garvis, Citrus and the one just replaced.
/// A running job holds its own link, so dropping the name takes nothing from it.
/// One that is over the bytes alone serves its job and is not kept.
fn prune_bases(dir: &Path) -> Result<()> {
    let mut bases = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        // Another lane may have dropped it since the listing.
        match entry.metadata() {
            Ok(meta) => bases.push((meta.modified()?, meta.len(), entry.path())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    bases.sort();
    let (mut kept, mut bytes) = (0, 0);
    for (_, len, path) in bases.iter().rev() {
        if kept == BASES || bytes + len > BASE_BYTES {
            drop_shared(path)?;
        } else {
            kept += 1;
            bytes += len;
        }
    }
    Ok(())
}

/// Remove a cached input; another lane may have done it first.
fn drop_shared(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => Ok(other?),
    }
}

fn execute_native(
    c: &mut Client,
    job: &Job,
    n: &Native,
    cpus: i32,
    start: Instant,
    lane: Slot,
    tools: &Path,
) -> Result<(&'static str, String)> {
    for id in [&n.head, &n.pin] {
        ensure!(
            id.len() == 40 && id.bytes().all(|x| x.is_ascii_hexdigit()),
            "bad git id"
        );
    }
    ensure!(
        !n.target.is_empty()
            && [&n.target, &n.profile].iter().all(|s| !s.starts_with('-')
                && s.bytes()
                    .all(|x| x.is_ascii_alphanumeric() || b"._-".contains(&x))),
        "bad target"
    );
    let home = std::path::PathBuf::from(std::env::var("HOME")?);
    let cache = home.join("cache");
    ensure!(cache.join(".mounted").is_file(), "cache volume unavailable");
    let input = tempfile::tempdir_in(&cache)?;
    let work = tempfile::tempdir_in(&cache)?;
    #[cfg(target_os = "macos")]
    let left = leftovers::Job::new(work.path(), &home)?;
    let android = android::target(&n.target);
    let lease_budget = |group: u32| {
        if android {
            // Admission budgets govern new claims. A claimed Android job runs
            // alone and keeps its parallelism while the trusted guards allow it.
            probe(group.max(1)).map(|_| cpus)
        } else {
            lane.sample(group)
        }
    };
    let eligible = || lease_budget(1).is_some_and(|p| p >= cpus);
    let exe = input.path().join("citrus");
    blob(c, job, &n.exe, &exe, eligible, start, lane)?;
    if let Some(base) = &n.base {
        blob(
            c,
            job,
            base,
            &input.path().join("base.pack"),
            eligible,
            start,
            lane,
        )?;
    }
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o500))?;
    blob(
        c,
        job,
        &n.pack,
        &input.path().join("tree.pack"),
        eligible,
        start,
        lane,
    )?;
    let root = root()?;
    // The sandbox only writes its own transcript. Bound what we copy to
    // the local rotated agent log and send to the pool on a failed job.
    // Hold the original descriptor. The task can rename files in its
    // workspace but cannot make the broker follow a link out of it.
    let mut output = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(work.path().join("executor.log"))?;
    let render_files = (n.target == render::TARGET)
        .then(|| render::create(work.path()))
        .transpose()?;
    // An Android build gets its persistent tree and an exclusive APK descriptor.
    let android_build = if android {
        ensure!(android::ready(tools), "android toolchain not installed");
        Some((android::cache(&home)?, android::create(work.path())?))
    } else {
        None
    };
    let mut cmd = Command::new("/usr/bin/sandbox-exec");
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("CARGO_BUILD_JOBS", cpus.to_string())
        .current_dir(work.path())
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(output.try_clone()?)
        .process_group(0);
    for (name, path) in [
        ("ROOT", root.as_path()),
        ("DATA", home.as_path()),
        ("TOOLS", tools),
        ("WORK", work.path()),
        ("INPUT", input.path()),
    ] {
        cmd.arg("-D").arg(format!("{name}={}", path.display()));
    }
    let worker = release::path();
    cmd.arg("-D").arg(format!(
        "WORKER={}",
        worker.as_deref().unwrap_or(tools).display()
    ));
    if let Some((dir, _)) = &android_build {
        cmd.env("CITRUS_ANDROID_CACHE", dir)
            .arg("-D")
            .arg(format!("ANDROID={}", dir.display()))
            .args(["-p", include_str!("../scripts/borrowed/android.sb")]);
    } else {
        cmd.args(["-p", include_str!("../scripts/borrowed/native.sb")]);
    }
    if let Some(dir) = worker {
        cmd.env("CITRUS_NO_PIN", "1")
            .arg(dir.join("citrus"))
            .args(["pool", "borrowed-task"]);
    } else {
        cmd.args([
            "/bin/bash",
            "-c",
            include_str!("../scripts/borrowed/native.sh"),
            "citrus-native",
        ]);
    }
    cmd.arg(tools)
        .arg(input.path())
        .arg(work.path())
        .args([&n.head, &n.pin, &n.target, &n.profile]);
    let status = guarded(c, job, cpus, start, cmd, lease_budget)?;
    #[cfg(target_os = "macos")]
    drop(left);
    let action = match status.and_then(|status| status.code()) {
        Some(0) if render_files.is_some() => {
            render::finish(
                c,
                job,
                start,
                render_files.context("missing render outputs")?,
            )?;
            return Ok(("uploaded", String::new()));
        }
        Some(0) if android_build.is_some() => {
            let (_, apk) = android_build.context("missing android output")?;
            android::finish(c, job, start, apk)?;
            return Ok(("uploaded", String::new()));
        }
        Some(0) => "pass",
        Some(78) => "fail",
        _ => "return",
    };
    let mut tail = String::new();
    if action != "pass" {
        log(&format!("slot {} {}: {action}", lane.index, n.target));
        match log_tail(&mut output) {
            Ok(text) => tail = text,
            Err(error) => log(&format!(
                "executor transcript unavailable: {}",
                error.kind()
            )),
        }
        if tail.is_empty() {
            tail = format!("broker: executor {action} before producing output\n");
        }
    }
    Ok((action, tail))
}

/// The end of the job's own transcript (about 200 lines): logged locally and, for a
/// failed or returned job, sent with the verdict (borrowed.job_log). The sandbox holds no
/// credentials, so the transcript carries none.
pub(super) fn log_tail(output: &mut fs::File) -> std::io::Result<String> {
    const LIMIT: u64 = 16384;
    let size = output.metadata()?.len();
    output.seek(std::io::SeekFrom::Start(size.saturating_sub(LIMIT)))?;
    let mut tail = Vec::new();
    output.take(LIMIT).read_to_end(&mut tail)?;
    let mut text = String::new();
    for line in String::from_utf8_lossy(&tail).lines() {
        let printable: String = line.chars().filter(|c| !c.is_control()).collect();
        log(&format!("executor: {printable}"));
        text.push_str(&printable);
        text.push('\n');
    }
    Ok(text)
}

fn poll(url: &str, raw: i32, tools: &Path, lane: Slot) -> Result<()> {
    let c = &mut pool::borrowed_connection(url)?;
    if probe(0) != Some(raw) {
        return Ok(());
    }
    if lane.index == 0
        && let Ok(current) = std::env::var("CITRUS_CHANNEL_GENERATION")
        && release::signed_update(c, current.parse::<i64>()?)?
    {
        log("authenticated a new generation; draining before update");
        DRAIN.store(true, Ordering::SeqCst);
    }
    if DRAIN.load(Ordering::SeqCst) {
        return Ok(());
    }
    let (total, slots) = lane.capacity(raw);
    let cpus = lane.budget(raw);
    let web = tools.join("bin/node").is_file()
        && tools.join("pnpm/pnpm").is_file()
        && tools.join("web.tar.gz").is_file();
    let android = android::ready(tools);
    let version =
        std::env::var("CITRUS_WORKER_VERSION").unwrap_or_else(|_| pool::VERSION.to_owned());
    let row = if c.query_one(
        "select to_regprocedure('borrowed.take_slot(int,int,int,boolean,text,boolean,boolean)') is not null",
        &[],
    )?.get::<_, bool>(0) {
        c.query_one(
            "select borrowed.take_slot($1,$2,$3,$4,$5,true,$6)",
            &[&total, &slots, &lane.index, &web, &version, &android],
        )?
    } else if c.query_one(
        "select to_regprocedure('borrowed.finish_render(text,real,bytea,bytea,bytea)') is not null",
        &[],
    )?.get::<_, bool>(0) {
        c.query_one(
            "select borrowed.take_slot($1,$2,$3,$4,$5,true)",
            &[&total, &slots, &lane.index, &web, &version],
        )?
    } else {
        c.query_one(
            "select borrowed.take_slot($1,$2,$3,$4,$5)",
            &[&total, &slots, &lane.index, &web, &version],
        )?
    };
    if let Some(value) = row.get::<_, Option<serde_json::Value>>(0) {
        let n: Native = serde_json::from_value(value)?;
        ensure!(cpus > 0, "ticket without budget");
        let job = Job {
            native: Some(lane),
            ticket: n.ticket.clone(),
            files: BTreeMap::new(),
            argv: Vec::new(),
        };
        let start = Instant::now();
        log(&format!(
            "slot {}: native lease received jobs={cpus}",
            lane.index
        ));
        let (action, tail) =
            execute_native(c, &job, &n, cpus, start, lane, tools).unwrap_or_else(|e| {
                let category = if e.is::<postgres::Error>() {
                    "database-error"
                } else if e.is::<std::io::Error>() {
                    "local-io"
                } else {
                    "input-error"
                };
                log(&format!("native execution failed: {category}"));
                diagnostics::job(c, &job, "prepare", category);
                ("return", format!("broker: {e:#}"))
            });
        log(&format!("{}: {action}", n.target));
        if action != "uploaded" {
            diagnostics::job(c, &job, "executor", action);
            // While the lease is still ours: the requester's `citrus log` shows why.
            if action != "pass"
                && !tail.is_empty()
                && c.query_one("select borrowed.job_log($1,$2)", &[&job.ticket, &tail])
                    .is_err()
            {
                log("pool rejected the executor transcript");
            }
            report(c, &job, action, start)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shared_snapshots_stay_within_their_number_and_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(1000);
        let put = |name: &str, len: u64, age: u64| {
            let file = fs::File::create(dir.path().join(name)).unwrap();
            file.set_len(len).unwrap();
            file.set_modified(old - std::time::Duration::from_secs(age))
                .unwrap();
        };
        let left = || {
            let mut names: Vec<_> = fs::read_dir(dir.path())
                .unwrap()
                .map(|x| x.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        for (age, name) in ["a", "b", "c", "d"].iter().enumerate() {
            put(name, 10, age as u64);
        }
        prune_bases(dir.path()).unwrap();
        assert_eq!(left(), ["a", "b", "c"]);
        // One that does not fit goes, though its job runs on (it has a link of its own),
        // and takes no other with it.
        put("b", BASE_BYTES, 1);
        prune_bases(dir.path()).unwrap();
        assert_eq!(left(), ["a", "c"]);
        put("a", BASE_BYTES + 1, 0);
        prune_bases(dir.path()).unwrap();
        assert_eq!(left(), ["c"]);
    }
    #[test]
    fn shares_fit_and_extra_slots_stop_on_a_drop() {
        let shares = |raw| {
            [0, 1, 2, 3].map(|index| {
                Slot {
                    index,
                    limit: MAX_SLOTS,
                    share: 13,
                }
                .budget(raw)
            })
        };
        assert_eq!(shares(13), [3, 3, 3, 4]);
        assert_eq!(shares(8), [3, 3, 3, 0]);
        assert_eq!(shares(4), [4, 0, 0, 0]);
        assert_eq!(shares(0), [0, 0, 0, 0]);
        for limit in 1..=MAX_SLOTS {
            for raw in [0, 2, 4, 6, 8, 13] {
                let sum: i32 = (0..limit)
                    .map(|index| {
                        Slot {
                            index,
                            limit,
                            share: 13,
                        }
                        .budget(raw)
                    })
                    .sum();
                assert_eq!(sum, if raw == 8 { 9 } else { raw });
            }
        }
    }
}
