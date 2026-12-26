//! Download fixed runtime files on the borrowed TLS connection. Execution is
//! a separate operation owned by the installed broker, under runtime.sb.
use super::*;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;

const MIB: usize = 1 << 20;
const FILES: [(&str, &str, usize, u32); 6] = [
    ("limactl", "bin/limactl", 96 * MIB, 0o500),
    (
        "lima-guestagent",
        "share/lima/lima-guestagent.Linux-aarch64.gz",
        64 * MIB,
        0o400,
    ),
    ("ubuntu.img", "ubuntu.img", 1536 * MIB, 0o400),
    (
        "docker-engine.tgz",
        "seed/docker-engine.tgz",
        256 * MIB,
        0o400,
    ),
    ("docker-compose", "seed/docker-compose", 96 * MIB, 0o400),
    ("hello.tar", "seed/hello.tar", 4 * MIB, 0o400),
];

struct File {
    name: &'static str,
    path: &'static str,
    size: usize,
    digest: String,
    mode: u32,
}

fn manifest(raw: &[u8], generation: i64) -> Result<Vec<File>> {
    ensure!(
        raw.len() <= 4096 && raw.ends_with(b"\n"),
        "invalid runtime manifest"
    );
    let mut lines = std::str::from_utf8(raw)?.lines();
    ensure!(
        generation > 0 && lines.next() == Some(format!("CITRUS_RUNTIME_V1 {generation}").as_str()),
        "invalid runtime generation"
    );
    let mut bundle = Vec::new();
    for (name, path, max, mode) in FILES {
        let line = lines.next().context("missing runtime file")?;
        let mut fields = line.split(' ');
        ensure!(fields.next() == Some(name), "unexpected runtime file");
        let size = fields.next().context("missing size")?.parse::<usize>()?;
        let digest = fields.next().context("missing digest")?;
        ensure!(
            size > 0
                && size <= max
                && fields.next().is_none()
                && digest.len() == 64
                && digest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "invalid runtime file metadata"
        );
        bundle.push(File {
            name,
            path,
            size,
            digest: digest.to_owned(),
            mode,
        });
    }
    ensure!(lines.next().is_none(), "extra runtime file");
    Ok(bundle)
}

fn signature(dir: &Path, key: &Path) -> Result<()> {
    ensure!(
        Command::new("/usr/bin/openssl")
            .args(["dgst", "-sha256", "-verify"])
            .arg(key)
            .args(["-signature", "signature", "manifest"])
            .current_dir(dir)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?
            .success(),
        "invalid runtime signature"
    );
    Ok(())
}

pub(super) fn fetch(
    c: &mut Client,
    parent: &Path,
    key: &Path,
    current: i64,
    diagnostics_enabled: bool,
    eligible: impl Fn() -> bool,
) -> Result<Option<(i64, tempfile::TempDir)>> {
    let Some(row) = c.query_opt("select * from borrowed.runtime_info()", &[])? else {
        return Ok(None);
    };
    let generation: i64 = row.get(0);
    if generation <= current {
        return Ok(None);
    }
    diagnostics::runtime(c, diagnostics_enabled, generation, "download", "started");
    let raw: Vec<u8> = row.get(1);
    let signed: Vec<u8> = row.get(2);
    ensure!(signed.len() <= 1024, "oversized runtime signature");
    let files = manifest(&raw, generation)?;
    let dir = tempfile::Builder::new()
        .prefix(".runtime-")
        .tempdir_in(parent)?;
    fs::write(dir.path().join("manifest"), raw)?;
    fs::write(dir.path().join("signature"), signed)?;
    signature(dir.path(), key)?;

    for file in files {
        let path = dir.path().join(file.path);
        let mut remaining = file.size;
        let mut hash = Sha256::new();
        fs::create_dir_all(path.parent().context("missing runtime directory")?)?;
        let mut out = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(file.mode)
            .open(path)?;
        for part in 0..file.size.div_ceil(MIB) as i32 {
            ensure!(eligible(), "runtime download interrupted");
            let data: Vec<u8> = c
                .query_one(
                    "select borrowed.runtime_part($1,$2,$3)",
                    &[&generation, &file.name, &part],
                )?
                .try_get(0)
                .context("runtime changed during download")?;
            ensure!(data.len() == remaining.min(MIB), "incorrect runtime length");
            hash.update(&data);
            out.write_all(&data)?;
            remaining -= data.len();
        }
        ensure!(
            hex::encode(hash.finalize()) == file.digest,
            "incorrect runtime digest"
        );
        out.sync_all()?;
    }
    // Return a staged generation. The caller validates in its fixed sandbox
    // and only then advances the current pointer.
    diagnostics::runtime(c, diagnostics_enabled, generation, "download", "verified");
    Ok(Some((generation, dir)))
}

fn staged(dir: &Path, key: &Path, generation: i64) -> Result<Vec<File>> {
    signature(dir, key)?;
    let listing = fs::read(dir.join("manifest"))?;
    let files = manifest(&listing, generation)?;
    for item in &files {
        let mut file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(dir.join(item.path))?;
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.len() == item.size as u64,
            "invalid local runtime file"
        );
        let mut hash = Sha256::new();
        let mut block = [0; 65536];
        loop {
            let count = file.read(&mut block)?;
            if count == 0 {
                break;
            }
            hash.update(&block[..count]);
        }
        ensure!(
            hex::encode(hash.finalize()) == item.digest,
            "local runtime digest mismatch"
        );
    }
    Ok(files)
}

/// A fresh guest boots, runs cloud-init and installs Docker from the seed
/// before its probe answers: about two minutes on a loaded 2-CPU host.
const VM_READY: Duration = Duration::from_secs(300);

struct Vm {
    runtime: PathBuf,
    work: tempfile::TempDir,
    process: std::process::Child,
}

impl Vm {
    fn command(runtime: &Path, work: &Path) -> Result<Command> {
        let root = root()?;
        let home = std::env::var("HOME")?;
        let tool = runtime.join("bin/limactl");
        let mut cmd = Command::new("/usr/bin/sandbox-exec");
        cmd.current_dir(work)
            .env_clear()
            .env("USER", "citrus")
            .env("HOME", work.join("home"))
            .env("TMPDIR", work.join("tmp"))
            .env("LIMA_HOME", work.join("i"))
            .env("XDG_CACHE_HOME", work.join("cache"))
            .env(
                "PATH",
                format!(
                    "{}:/usr/bin:/bin:/usr/sbin:/sbin",
                    runtime.join("bin").display()
                ),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .process_group(0);
        for (k, v) in [
            ("ROOT", root.as_path()),
            ("DATA", Path::new(&home)),
            ("VM", work),
            ("RUNTIME", runtime),
            ("SEED", &runtime.join("seed")),
        ] {
            cmd.arg("-D").arg(format!("{k}={}", v.display()));
        }
        cmd.args(["-p", include_str!("../scripts/borrowed/runtime.sb")])
            .arg(tool);
        Ok(cmd)
    }

    fn start(runtime: PathBuf, vm_dir: &Path, image: &str, cpus: i32) -> Result<Self> {
        let (vm_cpus, memory) = match cpus {
            4 | 6 | 8 => (4, 6),
            13 => (8, 8),
            _ => anyhow::bail!("VM has no CPU budget"),
        };
        let work = tempfile::Builder::new().prefix("v").tempdir_in(vm_dir)?;
        for part in ["home", "tmp", "i", "cache"] {
            fs::create_dir(work.path().join(part))?;
        }
        // This guest script is installed with the broker. The channel cannot
        // change privileges, networking, mounts or provisioning commands.
        let seed = runtime.join("seed");
        let seed_str = seed.to_str().context("runtime directory is not UTF-8")?;
        ensure!(
            seed_str
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b)),
            "invalid runtime path"
        );
        let provision = include_bytes!("../scripts/borrowed/runtime-guest.sh");
        let guest = seed.join("bootstrap-guest");
        fs::write(&guest, provision)?;
        let yaml = work.path().join("citrus.yaml");
        fs::write(
            &yaml,
            include_str!("../scripts/borrowed/runtime.yaml")
                .replace("@CPU@", &vm_cpus.to_string())
                .replace("@MEM@", &memory.to_string())
                .replace("@IMAGE@", image)
                .replace(
                    "@ROOT@",
                    runtime.to_str().context("runtime directory is not UTF-8")?,
                )
                .replace("@SEED@", seed_str),
        )?;
        let process = Self::command(&runtime, work.path())?
            .args(["start", "--tty=false", "--foreground"])
            .arg(format!("--timeout={}s", VM_READY.as_secs()))
            .arg(yaml)
            .stderr(fs::File::create_new(work.path().join("launcher.log"))?)
            .spawn()?;
        Ok(Self {
            runtime,
            work,
            process,
        })
    }

    fn healthy(&mut self, eligible: impl Fn() -> bool) -> Result<()> {
        let start = Instant::now();
        while eligible() && start.elapsed() < VM_READY {
            ensure!(self.process.try_wait()?.is_none(), "Lima start failed");
            let mut probe = Self::command(&self.runtime, self.work.path())?
                .args([
                    "shell",
                    "--workdir=/",
                    "citrus",
                    "sudo",
                    "/usr/local/bin/docker",
                    "run",
                    "--rm",
                    "--network",
                    "none",
                    "--pull",
                    "never",
                    "citrus/hello-world:arm64",
                ])
                .spawn()?;
            let launched = Instant::now();
            while eligible()
                && launched.elapsed() < Duration::from_secs(3)
                && start.elapsed() < VM_READY
            {
                if let Some(status) = probe.try_wait()? {
                    if status.success() {
                        return Ok(());
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            kill_vm(&mut probe);
        }
        anyhow::bail!("Lima did not pass its startup check")
    }

    fn start_error_code(&self, fallback: &'static str) -> &'static str {
        let instance = self.work.path().join("i/citrus");
        ["ha.stderr.log", "ha.stdout.log"]
            .into_iter()
            .filter_map(|name| diagnostics::tail(&instance.join(name)))
            .find_map(|tail| diagnostics::lima_code(&tail))
            .or_else(|| {
                diagnostics::tail(&self.work.path().join("launcher.log"))
                    .and_then(|tail| diagnostics::lima_code(&tail))
            })
            .unwrap_or(fallback)
    }

    fn start_check(&mut self, eligible: impl Fn() -> bool) -> Result<()> {
        self.healthy(&eligible).map_err(|error| {
            let reason = if !eligible() {
                "preempted"
            } else if self.process.try_wait().is_ok_and(|status| status.is_some()) {
                self.start_error_code("limactl-exit")
            } else {
                self.start_error_code("timeout")
            };
            log(&format!("limactl readiness: {reason}"));
            error.context(RuntimeReadiness(reason))
        })
    }
}

#[derive(Debug)]
struct RuntimeReadiness(&'static str);

impl std::fmt::Display for RuntimeReadiness {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

// Foreground Lima execs its host agent. Stop the tree, including any
// additional Lima processes, before giving the slot or disk back.
#[cfg(target_os = "macos")]
fn kill_vm(child: &mut std::process::Child) {
    if child.try_wait().is_ok_and(|s| s.is_some()) {
        return;
    }
    let mut pids = Vec::new();
    freeze_tree(child.id() as i32, &mut pids);
    for pid in pids.into_iter().rev() {
        // SAFETY: the descendants are frozen and the root is an unreaped child.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
    // SAFETY: the child owns the private process group.
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.wait();
}

#[cfg(not(target_os = "macos"))]
fn kill_vm(child: &mut std::process::Child) {
    let _ = child.kill();
    let _ = child.wait();
}

impl Drop for Vm {
    fn drop(&mut self) {
        kill_vm(&mut self.process);
    }
}

pub(super) fn runtime_eligible(raw: i32) -> bool {
    probe(1).is_some_and(|budget| budget >= raw)
}

pub(super) fn stage_and_test(url: &str, cpus: i32, eligible: impl Fn() -> bool) -> Result<()> {
    let home = PathBuf::from(std::env::var_os("HOME").context("missing HOME")?);
    let cache = home.join("cache");
    ensure!(cache.join(".mounted").is_file(), "cache volume unavailable");
    let store = cache.join("runtimes");
    // OpenSSH's temporary Unix socket must fit Darwin's 104-byte address.
    let vm_dir = cache.join("v");
    fs::create_dir_all(&vm_dir)?;
    let key = root()?.join("release.pem");
    fs::create_dir_all(&store)?;
    let current = fs::read_to_string(store.join("current"))
        .ok()
        .and_then(|n| n.trim().parse::<i64>().ok())
        .filter(|n| *n > 0)
        .unwrap_or_default();
    let mut c = pool::borrowed_connection(url)?;
    let diagnostics_enabled = diagnostics::available(&mut c);
    let last = std::cell::Cell::new(None::<Instant>);
    let download_eligible = || {
        if last
            .get()
            .is_some_and(|at| at.elapsed() < Duration::from_millis(750))
        {
            return true;
        }
        let ready = eligible();
        if ready {
            last.set(Some(Instant::now()));
        }
        ready
    };
    let Some((generation, candidate)) = fetch(
        &mut c,
        &store,
        &key,
        current,
        diagnostics_enabled,
        download_eligible,
    )?
    else {
        return Ok(());
    };
    let staged_dir = candidate;
    let files = staged(staged_dir.path(), &key, generation).inspect_err(|_| {
        diagnostics::runtime(&mut c, diagnostics_enabled, generation, "stage", "failed")
    })?;
    diagnostics::runtime(&mut c, diagnostics_enabled, generation, "stage", "verified");
    let image = files
        .iter()
        .find(|f| f.name == "ubuntu.img")
        .context("missing Lima image")?;
    let mut vm = Vm::start(staged_dir.path().to_owned(), &vm_dir, &image.digest, cpus)
        .inspect_err(|_| {
            diagnostics::runtime(&mut c, diagnostics_enabled, generation, "launch", "failed")
        })?;
    diagnostics::runtime(&mut c, diagnostics_enabled, generation, "launch", "started");
    vm.start_check(&eligible).inspect_err(|error| {
        let code = error
            .downcast_ref::<RuntimeReadiness>()
            .map_or("limactl-exit", |e| e.0);
        diagnostics::runtime(&mut c, diagnostics_enabled, generation, "readiness", code);
    })?;
    diagnostics::runtime(
        &mut c,
        diagnostics_enabled,
        generation,
        "readiness",
        "ready",
    );
    drop(vm);
    ensure!(eligible(), "became ineligible during runtime activation");
    let old = store.join(current.to_string());
    let activated = store.join(generation.to_string());
    fs::rename(staged_dir.path(), &activated)?;
    let mut pointer = tempfile::NamedTempFile::new_in(&store)?;
    writeln!(pointer, "{generation}")?;
    pointer.as_file().sync_all()?;
    if let Err(error) = pointer.persist(store.join("current")) {
        let _ = fs::remove_dir_all(activated);
        return Err(error.into());
    }
    // A failed candidate leaves the old pointer and old files intact.
    if current > 0 {
        let _ = fs::remove_dir_all(old);
    }
    log(&format!(
        "runtime generation={generation} passed sandboxed Lima/Docker readiness"
    ));
    diagnostics::runtime(&mut c, diagnostics_enabled, generation, "activate", "ready");
    Ok(())
}

#[derive(serde::Deserialize)]
struct Lease {
    ticket: String,
    pack: String,
    exe: String,
    assets: String,
    head: String,
    pin: String,
    profile: String,
    target: String,
    /// `{"dockerfile","target","context"}` of a run with an image.
    #[serde(default)]
    image: Option<serde_json::Value>,
    /// Short repository name for the runner's cache volume.
    #[serde(default)]
    repo: Option<String>,
}

/// The image recipe of a leased run, as safe relative snapshot paths.
fn image_recipe(lease: &Lease) -> Result<Option<[String; 4]>> {
    let Some(image) = &lease.image else {
        return Ok(None);
    };
    let field = |name: &str| {
        image
            .get(name)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let (file, target, context) = (field("dockerfile"), field("target"), field("context"));
    let repo = lease.repo.clone().unwrap_or_default();
    let safe = |value: &str, path: bool| {
        !value.is_empty()
            && !value.starts_with(['/', '-'])
            && !value.split('/').any(|part| part == ".." || part.is_empty())
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b) || (path && b == b'/'))
    };
    ensure!(
        safe(&file, true)
            && (target.is_empty() || safe(&target, false))
            && safe(&context, true)
            && safe(&repo, false),
        "invalid image recipe"
    );
    Ok(Some([file, target, context, repo]))
}

fn version() -> String {
    std::env::var("CITRUS_WORKER_VERSION").unwrap_or_else(|_| pool::VERSION.to_owned())
}

pub(super) fn run_job(url: &str, raw: i32, share: i32, limit: i32) -> Result<()> {
    let home = PathBuf::from(std::env::var_os("HOME").context("missing HOME")?);
    let cache = home.join("cache");
    let store = cache.join("runtimes");
    let Some(current) = fs::read_to_string(store.join("current"))
        .ok()
        .and_then(|n| n.trim().parse::<i64>().ok())
        .filter(|n| *n > 0)
    else {
        return Ok(());
    };
    let mut c = pool::borrowed_connection(url)?;
    if !c
        .query_one("select borrowed.vm_available()", &[])?
        .get::<_, bool>(0)
    {
        return Ok(());
    }
    let runtime = store.join(current.to_string());
    let files = staged(&runtime, &root()?.join("release.pem"), current)?;
    let image = files
        .iter()
        .find(|f| f.name == "ubuntu.img")
        .context("missing Lima image")?;
    let eligible = || runtime_eligible(raw) && !native::draining();
    ensure!(eligible(), "became ineligible before VM start");
    let diagnostics_enabled = diagnostics::available(&mut c);
    let mut vm = Vm::start(runtime, &cache.join("v"), &image.digest, raw).inspect_err(|_| {
        diagnostics::runtime(&mut c, diagnostics_enabled, current, "launch", "failed")
    })?;
    vm.start_check(eligible).inspect_err(|error| {
        let code = error
            .downcast_ref::<RuntimeReadiness>()
            .map_or("limactl-exit", |e| e.0);
        diagnostics::runtime(&mut c, diagnostics_enabled, current, "readiness", code);
    })?;
    // The database may have changed while the VM booted. Recheck admission
    // just before granting the Docker label and the exclusive lease.
    ensure!(eligible(), "became ineligible before VM claim");
    let Some(value) = c
        .query_one("select borrowed.take_vm($1,$2)", &[&raw, &version()])?
        .get::<_, Option<serde_json::Value>>(0)
    else {
        return Ok(());
    };
    let lease: Lease = serde_json::from_value(value)?;
    let slot = native::Slot {
        index: 0,
        limit,
        share,
    };
    let job = Job {
        native: Some(slot),
        ticket: lease.ticket.clone(),
        files: BTreeMap::new(),
        argv: Vec::new(),
    };
    let start = Instant::now();
    let action =
        execute_job(&mut c, &job, &lease, &vm, &cache, raw, slot, start).unwrap_or_else(|error| {
            log(&format!("runtime lease returned: {error:#}"));
            "return"
        });
    // The VM dies with its private disks and socket before another job can
    // run. No guest log is written to the pool.
    drop(vm);
    diagnostics::job(&mut c, &job, "executor", action);
    let verdict = report(&mut c, &job, action, start);
    c.query_one("select borrowed.vm_offline()", &[])?;
    verdict?;
    Ok(())
}

/// The owner's Docker Desktop, reached through the relay in the owner's
/// session, runs a Docker offer instead of a Lima VM (owner, hub 20462).
/// Docker jobs run in the broker's ordinary slots, at most this many at once,
/// beside native checks (Docker Desktop has 10-14 GiB on the MacBook).
pub(super) const DESKTOP_SLOTS: i32 = 2;

pub(super) fn run_desktop_job(url: &str, raw: i32, slot: native::Slot) -> Result<()> {
    let socket = Path::new(relay::SOCKET);
    if !socket.exists() {
        return Ok(());
    }
    let owner = relay::owner().context("missing Docker Desktop owner")?;
    let home = PathBuf::from(std::env::var_os("HOME").context("missing HOME")?);
    let cache = home.join("cache");
    ensure!(cache.join(".mounted").is_file(), "cache volume unavailable");
    let mut c = pool::borrowed_connection(url)?;
    if !c
        .query_one("select borrowed.vm_available()", &[])?
        .get::<_, bool>(0)
    {
        return Ok(());
    }
    // Docker Desktop may be quit or asleep: claim nothing it cannot run.
    if !relay::ping(socket) {
        return Ok(());
    }
    if slot.index >= DESKTOP_SLOTS || slot.sample(0).is_none_or(|n| n < 2) {
        return Ok(());
    }
    let Some(value) = c
        .query_one(
            "select borrowed.take_docker($1,$2,$3)",
            &[&raw, &version(), &slot.index],
        )?
        .get::<_, Option<serde_json::Value>>(0)
    else {
        return Ok(());
    };
    let lease: Lease = serde_json::from_value(value)?;
    let job = Job {
        native: Some(slot),
        ticket: lease.ticket.clone(),
        files: BTreeMap::new(),
        argv: Vec::new(),
    };
    let start = Instant::now();
    let mut tail = String::new();
    let action = execute_desktop(&mut c, &job, &lease, &owner, &cache, slot, start, &mut tail)
        .unwrap_or_else(|error| {
            log(&format!("docker lease returned: {error:#}"));
            tail = format!("broker: {error:#}");
            "return"
        });
    diagnostics::job(&mut c, &job, "executor", action);
    if action != "pass" {
        // A bounded tail of the job's own output: the check runs in a container
        // without the owner's files. The pool keeps it only for this ticket.
        let _ = c.query_one("select borrowed.job_log($1,$2)", &[&job.ticket, &tail]);
    }
    let verdict = report(&mut c, &job, action, start);
    c.query_one("select borrowed.docker_offline()", &[])?;
    verdict?;
    Ok(())
}

/// Docker CLI through the relay, authenticated as the job (`config.json`).
fn docker(config: &Path) -> Command {
    let mut cmd = Command::new("/Applications/Docker.app/Contents/Resources/bin/docker");
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", config)
        .env("DOCKER_HOST", format!("unix://{}", relay::SOCKET))
        .env("DOCKER_CONFIG", config)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

/// A preempted job is killed with its Docker client; its containers and
/// network are not.
fn remove_leftovers(config: &Path, ticket: &str) {
    let filter = format!("label=citrus.borrowed.ticket={ticket}");
    for (list, remove) in [
        (&["ps", "-aq"][..], &["rm", "-f"][..]),
        (&["network", "ls", "-q"][..], &["network", "rm"][..]),
    ] {
        let Ok(listing) = docker(config)
            .args(list)
            .args(["--filter", &filter])
            .stdout(Stdio::piped())
            .output()
        else {
            continue;
        };
        let ids: Vec<String> = String::from_utf8_lossy(&listing.stdout)
            .split_whitespace()
            .filter(|id| id.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(str::to_owned)
            .collect();
        if !ids.is_empty() {
            let _ = docker(config).args(remove).args(ids).status();
        }
    }
}

/// The work directory must be shared by Docker Desktop (/private is by
/// default; /Users is not after the owner removes it) and readable by its
/// file server, which runs as the owner. Files it creates stay removable.
/// It also holds the job's relay token and the Docker client configuration
/// that presents it; returns the header value.
/// One folder per slot, the same path every time: the runner's Cargo cache
/// volume (per slot) then reuses incremental builds of this source path.
struct SlotWork(PathBuf);

impl SlotWork {
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for SlotWork {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn desktop_work(owner: &str, index: i32) -> Result<(SlotWork, String)> {
    let path = PathBuf::from(format!("{}slot{index}", relay::WORK_PREFIX));
    if let Ok(meta) = fs::symlink_metadata(&path) {
        ensure!(
            meta.is_dir() && !meta.file_type().is_symlink(),
            "unexpected Docker work path"
        );
        fs::remove_dir_all(&path)?;
    }
    fs::create_dir(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
    let work = SlotWork(path);
    let name = work
        .path()
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .context("work directory name")?
        .to_owned();
    ensure!(
        work.path()
            .starts_with(relay::WORK_PREFIX.trim_end_matches(|c| c != '/'))
            && name
                .strip_prefix("citrus-docker.")
                .is_some_and(|s| s.bytes().all(|b| b.is_ascii_alphanumeric())),
        "unexpected Docker work directory"
    );
    let rights = "read,write,append,execute,delete,delete_child,readattr,writeattr,\
                  readextattr,writeextattr,readsecurity,file_inherit,directory_inherit";
    for user in [owner, "citrus"] {
        ensure!(
            Command::new("/bin/chmod")
                .args(["+a", &format!("user:{user} allow {rights}")])
                .arg(work.path())
                .status()?
                .success(),
            "cannot share the Docker work directory"
        );
    }
    let mut token = [0u8; 32];
    fs::File::open("/dev/urandom")?.read_exact(&mut token)?;
    let token = hex::encode(token);
    fs::write(work.path().join(relay::TOKEN_FILE), &token)?;
    let header = format!("{name}.{token}");
    let config = serde_json::json!({
        "HttpHeaders": { relay::HEADER: header },
        "cliPluginsExtraDirs": ["/Applications/Docker.app/Contents/Resources/cli-plugins"],
    })
    .to_string();
    for dir in ["home", "home/.docker", "docker-config"] {
        fs::create_dir(work.path().join(dir))?;
    }
    fs::write(work.path().join("home/.docker/config.json"), &config)?;
    fs::write(work.path().join("docker-config/config.json"), &config)?;
    Ok((work, header))
}

/// /usr/bin/git is an xcrun shim that writes a cache outside the sandbox;
/// the job calls the selected developer directory's git directly.
fn developer_dir() -> PathBuf {
    Command::new("/usr/bin/xcode-select")
        .arg("-p")
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|dir| PathBuf::from(dir.trim()))
        .filter(|dir| dir.join("usr/bin/git").is_file())
        .unwrap_or_else(|| PathBuf::from("/Library/Developer/CommandLineTools"))
}

#[allow(clippy::too_many_arguments)]
fn execute_desktop(
    c: &mut Client,
    job: &Job,
    lease: &Lease,
    owner: &str,
    cache: &Path,
    slot: native::Slot,
    start: Instant,
    tail: &mut String,
) -> Result<&'static str> {
    for id in [&lease.head, &lease.pin] {
        ensure!(
            id.len() == 40 && id.bytes().all(|n| n.is_ascii_hexdigit()),
            "invalid Docker git id"
        );
    }
    for value in [&lease.target, &lease.profile] {
        ensure!(
            !value.starts_with('-')
                && value
                    .bytes()
                    .all(|n| n.is_ascii_alphanumeric() || b"._-".contains(&n)),
            "invalid Docker target or profile"
        );
    }
    let input = tempfile::tempdir_in(cache)?;
    let cpus = slot
        .sample(1)
        .filter(|n| *n > 0)
        .context("Docker job preempted before download")?;
    for (name, digest) in [
        ("tree.pack", &lease.pack),
        ("citrus", &lease.exe),
        ("assets.tar", &lease.assets),
    ] {
        let eligible = || slot.sample(1).is_some_and(|p| p >= cpus);
        native::blob(
            c,
            job,
            digest,
            &input.path().join(name),
            eligible,
            start,
            slot,
        )?;
    }
    let (work, header) = desktop_work(owner, slot.index)?;
    let exe = work.path().join("citrus");
    fs::copy(input.path().join("citrus"), &exe)?;
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o555))?;
    let mut output = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(input.path().join("executor.log"))?;
    let data = std::env::var("HOME")?;
    #[cfg(target_os = "macos")]
    let left = leftovers::Job::new(work.path(), Path::new(&data))?;
    let mut command = Command::new("/usr/bin/sandbox-exec");
    command
        .current_dir(work.path())
        .env_clear()
        .env("USER", "citrus")
        .env("HOME", work.path().join("home"))
        .env("TMPDIR", work.path())
        .env(
            "PATH",
            format!(
                "/Applications/Docker.app/Contents/Resources/bin:{}/usr/bin:/usr/bin:/bin:/usr/sbin:/sbin",
                developer_dir().display()
            ),
        )
        .env("DOCKER_HOST", format!("unix://{}", relay::SOCKET))
        .env("DOCKER_CONFIG", work.path().join("home/.docker"))
        .env("CITRUS_DOCKER_JOB", &header)
        .env(
            "CITRUS_DOCKER_TCP",
            format!("tcp://host.docker.internal:{}", relay::PORT),
        );
    // Each slot's job gets its own state Postgres port on the shared host network.
    command.env(
        "CITRUS_DOCKER_STATE_PORT",
        (55439 + 10 * slot.index).to_string(),
    );
    if let Some([file, target, context, repo]) = image_recipe(lease)? {
        command
            .env("CITRUS_IMAGE_FILE", file)
            .env("CITRUS_IMAGE_TARGET", target)
            .env("CITRUS_IMAGE_CONTEXT", context)
            .env("CITRUS_IMAGE_REPO", format!("{repo}-s{}", slot.index));
    }
    for (k, v) in [
        ("ROOT", root()?),
        ("DATA", PathBuf::from(data)),
        ("WORK", work.path().to_owned()),
        ("INPUT", input.path().to_owned()),
        ("RELAY", PathBuf::from(relay::RUN)),
    ] {
        command.arg("-D").arg(format!("{k}={}", v.display()));
    }
    command
        .args(["-p", include_str!("../scripts/borrowed/runtime-docker.sb")])
        .args([
            "/bin/bash",
            "-c",
            include_str!("../scripts/borrowed/runtime-desktop-job.sh"),
            "citrus-docker",
            &lease.head,
            &lease.pin,
            &lease.target,
            &lease.profile,
        ])
        .arg(cpus.to_string())
        .arg(&lease.ticket)
        .arg(input.path())
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(output.try_clone()?)
        .process_group(0);
    let status = guarded(c, job, cpus, start, command, |group| {
        if native::draining() {
            None
        } else {
            slot.sample(group)
        }
    });
    // Before the containers: a live process could start another.
    #[cfg(target_os = "macos")]
    drop(left);
    remove_leftovers(&work.path().join("home/.docker"), &lease.ticket);
    match status?.and_then(|status| status.code()) {
        Some(0) => Ok("pass"),
        code => {
            *tail = output_tail(&mut output);
            let _ = native::log_tail(&mut output);
            Ok(if code == Some(78) { "fail" } else { "return" })
        }
    }
}

/// The last 4 KiB of a job's output, printable characters only.
fn output_tail(output: &mut fs::File) -> String {
    use std::io::Seek;
    const LIMIT: u64 = 4096;
    let size = output.metadata().map(|m| m.len()).unwrap_or_default();
    let mut bytes = Vec::new();
    if output
        .seek(std::io::SeekFrom::Start(size.saturating_sub(LIMIT)))
        .is_ok()
    {
        let _ = Read::take(&mut *output, LIMIT).read_to_end(&mut bytes);
    }
    String::from_utf8_lossy(&bytes)
        .chars()
        .filter(|c| *c == '\n' || !c.is_control())
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn execute_job(
    c: &mut Client,
    job: &Job,
    lease: &Lease,
    vm: &Vm,
    cache: &Path,
    raw: i32,
    slot: native::Slot,
    start: Instant,
) -> Result<&'static str> {
    for id in [&lease.head, &lease.pin] {
        ensure!(
            id.len() == 40 && id.bytes().all(|n| n.is_ascii_hexdigit()),
            "invalid VM git id"
        );
    }
    for value in [&lease.target, &lease.profile] {
        ensure!(
            !value.starts_with('-')
                && value
                    .bytes()
                    .all(|n| n.is_ascii_alphanumeric() || b"._-".contains(&n)),
            "invalid VM target or profile"
        );
    }
    let work = tempfile::tempdir_in(cache)?;
    ensure!(runtime_eligible(raw), "VM preempted before download");
    let cpus = slot
        .sample(1)
        .filter(|n| *n > 0)
        .context("VM preempted before download")?;
    for (name, digest) in [
        ("tree.pack", &lease.pack),
        ("citrus", &lease.exe),
        ("assets.tar", &lease.assets),
    ] {
        let eligible = || slot.sample(1).is_some_and(|p| p >= cpus);
        native::blob(
            c,
            job,
            digest,
            &work.path().join(name),
            eligible,
            start,
            slot,
        )?;
    }
    ensure!(runtime_eligible(raw), "VM eligibility changed");
    let archive_path = work.path().join("input.tar");
    let mut pack = Command::new("/usr/bin/tar");
    pack.args(["-cf"])
        .arg(&archive_path)
        .args(["tree.pack", "citrus", "assets.tar"])
        .env_clear()
        .env("COPYFILE_DISABLE", "1")
        .current_dir(work.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    ensure!(
        guarded(c, job, cpus, start, pack, |group| {
            (runtime_eligible(raw))
                .then(|| slot.sample(group))
                .flatten()
        })?
        .is_some_and(|status| status.success()),
        "VM input archive interrupted"
    );
    let mut output = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(work.path().join("executor.log"))?;
    let mut command = Vm::command(&vm.runtime, vm.work.path())?;
    command
        .args([
            "shell",
            "--preserve-env=false",
            "--workdir=/",
            "citrus",
            "sudo",
            "/bin/bash",
            "-c",
            include_str!("../scripts/borrowed/runtime-job.sh"),
            "citrus-vm",
            &lease.head,
            &lease.pin,
            &lease.target,
            &lease.profile,
        ])
        .arg(if raw == 13 { "8" } else { "4" })
        .stdin(fs::File::open(archive_path)?)
        .stdout(output.try_clone()?)
        .stderr(output.try_clone()?);
    let status = guarded(c, job, cpus, start, command, |group| {
        if runtime_eligible(raw) && !native::draining() {
            slot.sample(group)
        } else {
            None
        }
    })?;
    match status.and_then(|status| status.code()) {
        Some(0) => Ok("pass"),
        code => {
            let _ = native::log_tail(&mut output);
            Ok(if code == Some(78) { "fail" } else { "return" })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn manifest_excludes_arbitrary_paths_and_oversized_files() {
        let mut listing = "CITRUS_RUNTIME_V1 1\n".to_owned();
        for (name, _, _, _) in FILES {
            listing += &format!("{name} 42 {}\n", "a".repeat(64));
        }
        assert_eq!(manifest(listing.as_bytes(), 1).unwrap().len(), FILES.len());
        assert!(manifest(listing.as_bytes(), 2).is_err());
        assert!(manifest(listing.replace("limactl", "../limactl").as_bytes(), 1).is_err());
        assert!(manifest(listing.replace(" 42 ", " 2147483648 ").as_bytes(), 1).is_err());
        assert!(manifest(format!("{listing}extra\n").as_bytes(), 1).is_err());
    }

    /// The Docker job reaches only the relay socket; other sockets and the
    /// agent's data stay closed.
    #[cfg(target_os = "macos")]
    #[test]
    fn docker_profile_opens_only_the_relay_socket() {
        let base = tempfile::tempdir().unwrap();
        let base = base.path().canonicalize().unwrap();
        let (relay, other, work, input, data) = (
            base.join("relay"),
            base.join("other"),
            base.join("work"),
            base.join("input"),
            base.join("data"),
        );
        for dir in [&relay, &other, &work, &input, &data] {
            fs::create_dir(dir).unwrap();
        }
        fs::write(data.join("secret"), "x").unwrap();
        let _a = std::os::unix::net::UnixListener::bind(relay.join("docker.sock")).unwrap();
        let _b = std::os::unix::net::UnixListener::bind(other.join("docker.sock")).unwrap();
        let run = |script: &str| {
            let output = Command::new("/usr/bin/sandbox-exec")
                .args(["-D", &format!("ROOT={}", base.join("root").display())])
                .args(["-D", &format!("DATA={}", data.display())])
                .args(["-D", &format!("WORK={}", work.display())])
                .args(["-D", &format!("INPUT={}", input.display())])
                .args(["-D", &format!("RELAY={}", relay.display())])
                .args(["-p", include_str!("../scripts/borrowed/runtime-docker.sb")])
                .args(["/usr/bin/perl", "-MIO::Socket::UNIX", "-e", script])
                .output()
                .unwrap();
            (
                output.status.success(),
                String::from_utf8_lossy(&output.stderr).into_owned(),
            )
        };
        let connect = |path: &Path| {
            format!(
                "IO::Socket::UNIX->new(Peer=>q{{{}}}) or die $!",
                path.join("docker.sock").display()
            )
        };
        let (_, stderr) = run("1");
        if stderr.contains("sandbox_apply") {
            return;
        }
        assert!(run(&connect(&relay)).0);
        assert!(!run(&connect(&other)).0);
        assert!(
            !run(&format!(
                "open(F, q{{{}}}) or die",
                data.join("secret").display()
            ))
            .0
        );
        assert!(
            run(&format!(
                "open(F, q{{>{}}}) or die",
                work.join("x").display()
            ))
            .0
        );
    }

    #[test]
    fn desktop_job_script_parses() {
        let status = Command::new("/bin/bash")
            .args([
                "-n",
                "-c",
                include_str!("../scripts/borrowed/runtime-desktop-job.sh"),
            ])
            .status()
            .unwrap();
        assert!(status.success());
    }

    /// Lima lstat()s every ancestor of LIMA_HOME (`lstat /Users: operation
    /// not permitted` on the MacBook); the rest of the account stays closed.
    #[cfg(target_os = "macos")]
    #[test]
    fn runtime_profile_lets_lima_resolve_ancestors_only() {
        let data = tempfile::tempdir().unwrap();
        let data = data.path().canonicalize().unwrap();
        let vm = data.join("cache/v/v1");
        let runtime = data.join("cache/runtimes/7");
        let seed = runtime.join("seed");
        for dir in [&vm, &seed, &data.join("private")] {
            fs::create_dir_all(dir).unwrap();
        }
        let sandboxed = |path: &Path| {
            let output = Command::new("/usr/bin/sandbox-exec")
                .args(["-D", &format!("ROOT={}", data.join("private").display())])
                .args(["-D", &format!("DATA={}", data.display())])
                .args(["-D", &format!("VM={}", vm.display())])
                .args(["-D", &format!("RUNTIME={}", runtime.display())])
                .args(["-D", &format!("SEED={}", seed.display())])
                .args(["-p", include_str!("../scripts/borrowed/runtime.sb")])
                .args(["/bin/ls", "-ld"])
                .arg(path)
                .output()
                .unwrap();
            (
                output.status.success(),
                String::from_utf8_lossy(&output.stderr).into_owned(),
            )
        };
        let (_, stderr) = sandboxed(Path::new("/"));
        if stderr.contains("sandbox_apply") {
            // Nested sandboxes (some agent sessions) cannot apply a profile.
            return;
        }
        for ancestor in vm.ancestors().chain(runtime.ancestors()) {
            assert!(sandboxed(ancestor).0, "{}", ancestor.display());
        }
        fs::write(data.join("secret"), "x").unwrap();
        assert!(!sandboxed(&data.join("secret")).0);
    }
}
