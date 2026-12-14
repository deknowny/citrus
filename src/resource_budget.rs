//! Mac-wide reservations. The same lock covers selection and reservation in
//! the lanes and the pool, including the time before an executor starts.
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::Command;

use anyhow::Result;
use serde::{Deserialize, Serialize};

const MIB: u64 = 1024;
const HEADROOM: u64 = 2 * MIB;
const IOS_ACTION: u64 = 2 * MIB;
const IOS_BASE: u64 = MIB;
pub const CLASSES: &[&str] = &["tiny", "light", "cargo", "docker", "sim", "swift", "heavy"];
pub const CPUS_ENV: &str = "CITRUS_RESOURCE_CPUS";
const RAM_ENV: &str = "CITRUS_RESOURCE_RSS_MIB";

pub fn local() -> bool {
    enabled()
        && ["CITRUS_POOL_RUN", "CITRUS_LANE", CPUS_ENV]
            .iter()
            .all(|key| std::env::var_os(key).is_none_or(|value| value.is_empty()))
}

pub fn inherited_ios_jobs() -> Option<usize> {
    let ram: u64 = std::env::var(RAM_ENV).ok()?.parse().ok()?;
    let cores: usize = std::env::var(CPUS_ENV).ok()?.parse().ok()?;
    Some(
        cores
            .min((ram.saturating_sub(IOS_BASE) / IOS_ACTION) as usize)
            .max(1),
    )
}

pub fn enabled() -> bool {
    crate::admission::managed() && crate::lanes::root().join("budget.enabled").is_file()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub rss_mib: u64,
    pub cores: usize,
}

pub fn default_profile(class: &str, cpus: usize) -> Profile {
    let (rss_mib, cores) = match class {
        "tiny" => (512, 1),
        "light" => (1536, 2),
        "cargo" => (4 * MIB, cpus),
        "docker" => (6 * MIB, cpus),
        "sim" => (3 * MIB, 2),
        "swift" => (5 * MIB, cpus),
        _ => (3 * MIB, cpus),
    };
    Profile {
        rss_mib,
        cores: cores.min(cpus),
    }
}

pub fn heavy(class: &str) -> bool {
    !matches!(class, "light" | "tiny")
}

// Inspect argv as well as the name. A check called lint may invoke a full
// build or depend on a simulator, and those requirements take precedence.
pub fn class(lane: &str, name: &str, argv: &str) -> &'static str {
    let base = crate::admission::class(lane, argv);
    if matches!(base, "swift" | "sim" | "docker") || argv.contains("ios compile") {
        return if argv.contains("ios compile") {
            "swift"
        } else {
            base
        };
    }
    let leaf = name.rsplit('.').next().unwrap_or(name);
    if argv.contains("cargo fmt")
        || (name == "docs" || name.starts_with("docs.")) && base == "heavy"
        || matches!(leaf, "fmt" | "format") && !argv.contains("cargo build")
    {
        return "tiny";
    }
    if argv.contains("cargo check")
        || argv.contains("cargo clippy")
        || argv.contains("pytest")
        || argv.contains("-m unittest")
        || argv.contains("pnpm typecheck")
        || argv.contains("pnpm lint")
        || argv.contains("tsc --noEmit")
        || argv.contains("ruff check")
        || base == "heavy" && matches!(leaf, "lint" | "typecheck")
    {
        return "light";
    }
    base
}

pub fn declared_jobs(argv: &[String]) -> Option<usize> {
    let words: Vec<_> = argv.iter().flat_map(|arg| arg.split_whitespace()).collect();
    words
        .iter()
        .enumerate()
        .filter_map(|(i, word)| {
            let n = if matches!(*word, "--jobs" | "-j" | "--max-workers" | "--parallel") {
                *words.get(i + 1)?
            } else {
                word.strip_prefix("-j")
                    .or_else(|| word.strip_prefix("--jobs="))
                    .or_else(|| word.strip_prefix("--max-workers="))
                    .or_else(|| word.strip_prefix("--parallel="))?
            };
            n.trim_matches(|c| matches!(c, '\'' | '"'))
                .parse::<usize>()
                .ok()
                .filter(|n| *n > 0)
        })
        .max()
}

pub fn local_repo(dir: &std::path::Path) -> String {
    let remote = std::env::var("CITRUS_POOL_REMOTE").unwrap_or_else(|_| "origin".into());
    Command::new("git")
        .current_dir(dir)
        .args(["remote", "get-url", &remote])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map_or_else(
            || dir.to_string_lossy().into_owned(),
            |out| String::from_utf8_lossy(&out.stdout).trim().to_owned(),
        )
}

pub fn key(repo: &str, kind: &str, name: &str, class: &str) -> String {
    // Match the pool's SQL key. JSON escapes the field separator on disk.
    use sha2::{Digest, Sha256};
    let repo = hex::encode(Sha256::digest(repo.as_bytes()));
    format!("{repo}\u{1f}{kind}\u{1f}{name}\u{1f}{class}")
}

pub struct Profiles(BTreeMap<String, Profile>);

impl Profiles {
    pub fn load() -> Self {
        let mut peaks = BTreeMap::<String, Profile>::new();
        for finished in crate::lanes::history(crate::lanes::now() - 30. * 86400.) {
            if let Some((key, peak)) = finished.resource_key.zip(finished.peak)
                && finished.outcome == "passed"
            {
                let profile = peaks.entry(key).or_default();
                profile.rss_mib = profile.rss_mib.max(peak.rss_mib);
                profile.cores = profile.cores.max(peak.cores);
            }
        }
        Self(peaks)
    }

    pub fn peak(&self, key: &str) -> Option<Profile> {
        self.0.get(key).copied()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, Profile)> {
        self.0.iter().map(|(key, profile)| (key.as_str(), *profile))
    }
}

pub fn estimate(peak: Option<Profile>, class: &str, cpus: usize) -> Profile {
    let default = default_profile(class, cpus);
    let Some(peak) = peak.filter(|p| p.rss_mib > 0 && p.cores > 0 && class != "docker") else {
        return default;
    };
    Profile {
        rss_mib: (peak.rss_mib + peak.rss_mib / 4).max(default.rss_mib),
        cores: peak.cores.max(default.cores.min(2)).min(cpus),
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Budget {
    pub ram_mib: u64,
    pub cores: usize,
}

impl Budget {
    pub fn fits(self, request: Profile) -> bool {
        request.rss_mib <= self.ram_mib && request.cores <= self.cores
    }

    pub fn ios(self, explicit: Option<usize>) -> Option<Profile> {
        let available = (self.ram_mib.saturating_sub(IOS_BASE) / IOS_ACTION) as usize;
        let ceiling = available.min(self.cores);
        let jobs = explicit.unwrap_or_else(|| {
            // Leave room for short checks if it still permits progress.
            ceiling
                .min(self.cores.saturating_sub(2).max(1))
                .min((available.saturating_sub(1)).max(1))
        });
        (jobs > 0 && jobs <= ceiling).then(|| Profile {
            rss_mib: IOS_BASE + jobs as u64 * IOS_ACTION,
            cores: jobs,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct Used {
    profile: Profile,
    child: u32,
}

pub struct Check {
    pub key: String,
    pub wait: f64,
    pub label: String,
}

pub struct Reservation {
    pub check: Option<Check>,
    path: PathBuf,
    _lease: File,
    used: Used,
}

impl Reservation {
    pub fn attach(&mut self, child: u32) -> Result<()> {
        self.used.child = child;
        self.save()
    }

    fn save(&self) -> Result<()> {
        let temporary = self.path.with_extension("tmp");
        std::fs::write(&temporary, serde_json::to_vec(&self.used)?)?;
        std::fs::rename(temporary, &self.path)?;
        Ok(())
    }

    pub fn configure(&self, command: &mut Command) {
        let cores = self.used.profile.cores.to_string();
        command
            .env(CPUS_ENV, &cores)
            .env("CARGO_BUILD_JOBS", &cores)
            .env("RAYON_NUM_THREADS", &cores)
            .env(RAM_ENV, self.used.profile.rss_mib.to_string());
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(self.path.with_extension("lock"));
    }
}

static SEQUENCE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub struct Host {
    dir: PathBuf,
    _lock: File,
    pub budget: Budget,
    pub cpus: usize,
}

fn lock(path: &std::path::Path, mode: libc::c_int) -> std::io::Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    // SAFETY: this descriptor is owned by file.
    if unsafe { libc::flock(file.as_raw_fd(), mode) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(file)
}

impl Host {
    pub fn open() -> Result<Self> {
        let dir = crate::lanes::root().join("reservations");
        std::fs::create_dir_all(&dir)?;
        let guard = lock(&dir.join("guard"), libc::LOCK_EX)?;
        let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
        let memory = crate::admission::sample();
        let healthy = memory.as_ref().filter(|m| m.blocked().is_none());
        let table = ProcessTable::sample();
        let mut used = Profile::default();
        let mut growth = 0u64;
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let bytes = match std::fs::read(&path) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            let active: Used = serde_json::from_slice(&bytes)?;
            let child = i64::from(active.child);
            let lease_path = path.with_extension("lock");
            if let Ok(_stale) = lock(&lease_path, libc::LOCK_EX | libc::LOCK_NB)
                && (child == 0
                    || table
                        .as_ref()
                        .is_some_and(|table| !table.0.contains_key(&child)))
            {
                let _ = std::fs::remove_file(&path);
                let _ = std::fs::remove_file(lease_path);
                continue;
            }
            used.cores = used.cores.saturating_add(active.profile.cores);
            used.rss_mib = used.rss_mib.saturating_add(active.profile.rss_mib);
            let resident = table.as_ref().map_or(0, |table| table.peak(child).rss_mib);
            // Live memory already excludes resident pages. Credit only part of
            // the sampled RSS, which can count shared pages more than once.
            let credit = (resident / 2).min(active.profile.rss_mib);
            growth = growth.saturating_add(active.profile.rss_mib - credit);
        }
        let budget = healthy.map_or(
            Budget {
                ram_mib: 0,
                cores: 0,
            },
            |m| {
                let live = crate::sched::Memory::of(m).effective_gib() * MIB;
                let reserved = (m.total_gib * MIB).saturating_sub(used.rss_mib);
                Budget {
                    ram_mib: live
                        .saturating_sub(growth)
                        .min(reserved)
                        .saturating_sub(HEADROOM),
                    cores: cpus.saturating_sub(used.cores).min(
                        m.cpu_busy_fraction
                            .map_or(0, |busy| (cpus as f64 * (1. - busy)).ceil() as usize),
                    ),
                }
            },
        );
        Ok(Self {
            dir,
            _lock: guard,
            budget,
            cpus,
        })
    }

    #[cfg(test)]
    pub fn for_test(path: &std::path::Path, budget: Budget, cpus: usize) -> Self {
        Self {
            dir: path.to_owned(),
            _lock: lock(&path.join("guard"), libc::LOCK_EX).unwrap(),
            budget,
            cpus,
        }
    }

    pub fn reserve(&self, profile: Profile) -> Result<Reservation> {
        anyhow::ensure!(self.budget.fits(profile), "resource budget exhausted");
        let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = self
            .dir
            .join(format!("{}-{sequence}.json", std::process::id()));
        let _lease = lock(&path.with_extension("lock"), libc::LOCK_EX | libc::LOCK_NB)?;
        let reservation = Reservation {
            check: None,
            path,
            _lease,
            used: Used { profile, child: 0 },
        };
        reservation.save()?;
        Ok(reservation)
    }
}

pub struct ProcessTable(BTreeMap<i64, (i64, u64, f64)>);

impl ProcessTable {
    fn sample() -> Option<Self> {
        let out = Command::new("/bin/ps")
            .args(["-ax", "-o", "pid=,ppid=,rss=,%cpu="])
            .env("LC_ALL", "C")
            .output()
            .ok()?;
        out.status.success().then(|| {
            Self(
                String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .filter_map(|line| {
                        let mut fields = line.split_whitespace();
                        let pid = fields.next()?.parse().ok()?;
                        Some((
                            pid,
                            (
                                fields.next()?.parse().ok()?,
                                fields.next()?.parse().ok()?,
                                fields.next()?.parse::<f64>().ok()?,
                            ),
                        ))
                    })
                    .collect(),
            )
        })
    }

    fn peak(&self, root: i64) -> Profile {
        if root <= 0 {
            return Profile::default();
        }
        let (mut rss_kib, mut cpu_percent) = (0u64, 0.0);
        for (&pid, &(_, rss, cpu)) in &self.0 {
            let mut parent = pid;
            while parent > 1 {
                if parent == root {
                    rss_kib += rss;
                    cpu_percent += cpu;
                    break;
                }
                let Some(&(next, _, _)) = self.0.get(&parent) else {
                    break;
                };
                parent = next;
            }
        }
        Profile {
            rss_mib: rss_kib.div_ceil(MIB),
            cores: (cpu_percent / 100.).ceil() as usize,
        }
    }
}

#[derive(Default)]
pub struct Monitor {
    at: Option<std::time::Instant>,
    pub peak: Profile,
}

impl Monitor {
    pub fn tick(&mut self, child: u32) {
        if self.at.is_none_or(|at| at.elapsed().as_millis() >= 500) {
            self.at = Some(std::time::Instant::now());
            if let Some(table) = ProcessTable::sample() {
                let peak = table.peak(i64::from(child));
                self.peak.rss_mib = self.peak.rss_mib.max(peak.rss_mib);
                self.peak.cores = self.peak.cores.max(peak.cores);
            }
        }
    }

    pub fn report(&self, label: &str) -> Option<String> {
        (self.peak.rss_mib > 0).then(|| {
            format!(
                "CITRUS_RESOURCE target={label} peak_rss_bytes={} peak_cpu_cores={}",
                self.peak.rss_mib << 20,
                self.peak.cores
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declared_peaks_and_swap_headroom() {
        let job = declared_jobs(&["cargo".into(), "build".into(), "-j11".into()]);
        assert_eq!(job, Some(11));
        assert_eq!(declared_jobs(&["bazel build --jobs=8".into()]), Some(8));
        assert_eq!(
            declared_jobs(&["./gradlew --max-workers 6".into()]),
            Some(6)
        );
        let full = Budget {
            ram_mib: 12 * MIB,
            cores: 11,
        };
        let build = full.ios(Some(2)).unwrap();
        assert_eq!(
            build,
            Profile {
                rss_mib: 5 * MIB,
                cores: 2
            }
        );
        assert_eq!(full.ios(None).unwrap().cores, 4);
        let light = default_profile("light", 11);
        assert!(
            Budget {
                ram_mib: 2 * MIB,
                cores: 9
            }
            .fits(light)
        );
        assert!(
            !Budget {
                ram_mib: MIB,
                cores: 9
            }
            .fits(light)
        );
        // Even when all 11 reserved build workers briefly use one core.
        assert!(
            !Budget {
                ram_mib: 10 * MIB,
                cores: 0
            }
            .fits(light)
        );
        assert_eq!(
            estimate(
                Some(Profile {
                    rss_mib: 2048,
                    cores: 5
                }),
                "light",
                11
            ),
            Profile {
                rss_mib: 2560,
                cores: 5
            },
        );
    }

    #[test]
    fn cold_checks_keep_their_resource_class() {
        assert_eq!(class("heavy", "docs.links", "hrust docs.hrs"), "tiny");
        assert_eq!(
            class("heavy", "lint", "cargo clippy --all-targets"),
            "light"
        );
        assert_eq!(class("heavy", "test", "python3 -m pytest"), "light");
        assert_eq!(class("heavy", "types", "pnpm typecheck"), "light");
        assert_eq!(class("heavy", "fmt", "docker buildx build"), "docker");
        assert_eq!(class("mac-xcode", "fmt", "xcodebuild"), "swift");
    }

    #[test]
    fn replay_capped_ios_with_native_checks() {
        // 12 GiB free before admission, after host headroom. The fixture
        // gives checks the same arrival times and durations on both policies.
        let now = 60;
        let build_end = 46 * 60;
        let durations = [60, 120, 120];
        let checks = [
            default_profile("tiny", 11),
            default_profile("light", 11),
            default_profile("light", 11),
        ];
        let build = Budget {
            ram_mib: 12 * MIB,
            cores: 11,
        }
        .ios(Some(2))
        .unwrap();
        let old = crate::sched::agent_turn(&crate::sched::AgentView {
            mac: true,
            slots: 3,
            free: 3,
            allowed: 3,
            exclusive_holder: Some("iOS compile".into()),
            ..Default::default()
        });
        let new = crate::sched::agent_turn(&crate::sched::AgentView {
            mac: true,
            slots: 3,
            free: 3,
            allowed: 3,
            resource_budget: true,
            memory: Some(crate::sched::Memory {
                available_gib: 7,
                total_gib: 18,
                free_percent: 55,
                ..Default::default()
            }),
            ..Default::default()
        });
        assert_eq!(old.limit, 0);
        assert_eq!(new.limit, 3);
        let mut budget = Budget {
            ram_mib: 12 * MIB - build.rss_mib,
            cores: 11 - build.cores,
        };
        let core_seconds: usize = checks
            .into_iter()
            .zip(durations)
            .map(|(check, duration)| {
                assert!(budget.fits(check));
                budget.ram_mib -= check.rss_mib;
                budget.cores -= check.cores;
                check.cores * duration
            })
            .sum();
        let old_util = 100. * (build.cores * build_end) as f64 / (build_end * 11) as f64;
        let new_util =
            100. * (build.cores * build_end + core_seconds) as f64 / (build_end * 11) as f64;
        println!(
            "fixture: mean wait {} s -> 0 s, modeled CPU {old_util:.1}% -> {new_util:.1}%, peak {} -> {} cores",
            build_end - now,
            build.cores,
            11 - budget.cores
        );
    }
}
