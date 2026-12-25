//! Memory admission shared by Mac lanes and the pool. The sample lives on
//! the host so a fresh lane process sees paging measured by the agent.
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::os::fd::AsRawFd;
use std::process::Command;

use serde::{Deserialize, Serialize};

pub const CLASSES: &[(&str, u64)] = &[
    ("swift", 5),
    ("docker", 6),
    // As an Xcode build: an Android emulator of a lease used 6.3 GiB at the
    // median (seven leases, 17-23.12), and it was taken for 3.
    ("sim", 5),
    ("cargo", 4),
    ("heavy", 3),
    ("browser", 2),
    // 14 tabs of the signed-in Chrome and its own processes: under a GiB each.
    ("browser-tab", 1),
];

const MAX_BACKGROUND_PAGING_PER_SECOND: f64 = 64.0;
const MAX_BACKGROUND_SWAPOUTS_PER_SECOND: f64 = 50.0;
/// Paging above the limits blocks only once it lasted this long: a burst
/// while a build links is not pressure (13.12: the pool stood 30 minutes on
/// 1.9 pageouts/s with 61% of memory free).
const SUSTAINED_SECONDS: f64 = 60.0;
/// Owner 20.12 (hub 24836): the Mac going to swap is an alarm and work must
/// fit in RAM, so new work waits below 30% free (was 25%).
const PRESSURE_FLOOR_PERCENT: u8 = 30;
const PAGING_HEADROOM_FREE_PERCENT: u8 = 30;
/// Swap is judged by its growth over this window, not by its size: macOS
/// keeps old pages in swap long after memory is free again (21.12: the pool
/// stood on 1.9 GiB of swap with 53% of memory free).
const SWAP_WINDOW_SECONDS: f64 = 300.0;
/// Growth over [`SWAP_WINDOW_SECONDS`] that means the Mac is swapping now.
const SWAP_GROWTH_MIB: f64 = 256.0;
/// With this much memory free, growing swap is macOS parking idle pages, not
/// pressure (21.12: 504 MiB in 5 minutes during an iOS build with 73% free).
const SWAP_HEADROOM_FREE_PERCENT: u8 = 50;

pub fn class(lane: &str, command: &str) -> &'static str {
    if lane == "mac-sim" || lane == crate::devices::ANDROID_LANE {
        return "sim";
    }
    if lane == crate::browser::LANE {
        return "browser";
    }
    if lane == crate::browser::CHROME_LANE {
        return "browser-tab";
    }
    let mut result = "heavy";
    for token in command.split(|c: char| c.is_whitespace() || "'\";|&".contains(c)) {
        let tool = token.rsplit('/').next().unwrap_or(token);
        if matches!(tool, "docker" | "docker-compose" | "buildx") {
            return "docker";
        }
        if tool.starts_with("swift")
            || matches!(tool, "bazel" | "bazelisk" | "xcodebuild" | "mac-xcode")
        {
            return "swift";
        }
        if matches!(tool, "simctl" | "mac-sim") {
            return "sim";
        }
        if matches!(tool, "rustc" | "cargo" | "clippy") {
            result = "cargo";
        }
    }
    if lane == "mac-xcode" { "swift" } else { result }
}

/// The memory one `class` command reserves (GiB, 0: none known).
pub fn reserved_gib(class: &str) -> u64 {
    CLASSES
        .iter()
        .find(|(name, _)| *name == class)
        .map_or(0, |(_, gib)| *gib)
}

/// Every live process as (pid, parent, group).
#[cfg(target_os = "macos")]
fn process_parents() -> Vec<(i32, i32, i32)> {
    // SAFETY: a null buffer asks only for the number of processes.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    let mut pids = vec![0i32; usize::try_from(count).unwrap_or(0) + 64];
    let bytes = (pids.len() * std::mem::size_of::<i32>()) as libc::c_int;
    // SAFETY: the buffer holds `bytes` bytes of pids.
    let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    pids.truncate(usize::try_from(count).unwrap_or(0));
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    pids.into_iter()
        .filter(|pid| *pid > 1)
        .filter_map(|pid| {
            let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
            // SAFETY: the buffer has the size and type this flavor writes.
            let read = unsafe {
                libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDTBSDINFO,
                    0,
                    info.as_mut_ptr().cast(),
                    size,
                )
            };
            // SAFETY: a full read initialized the structure.
            let info = (read == size).then(|| unsafe { info.assume_init() })?;
            Some((
                pid,
                i32::try_from(info.pbi_ppid).ok()?,
                i32::try_from(info.pbi_pgid).ok()?,
            ))
        })
        .collect()
}

/// Memory footprint of one process (bytes): resident, compressed and swapped,
/// so it does not shrink while the Mac pages the process out, as RSS does.
#[cfg(target_os = "macos")]
pub fn footprint(pid: i32) -> u64 {
    let mut info = std::mem::MaybeUninit::<libc::rusage_info_v2>::zeroed();
    // SAFETY: the buffer has the type RUSAGE_INFO_V2 writes; zero is valid for it.
    let (status, info) = unsafe {
        let status = libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, info.as_mut_ptr().cast());
        (status, info.assume_init())
    };
    if status == 0 {
        info.ri_phys_footprint
    } else {
        0
    }
}

/// Memory of `root` with every descendant and group member: MiB and pids.
#[cfg(target_os = "macos")]
pub fn tree_footprint(root: i32) -> (u64, Vec<i32>) {
    let table = process_parents();
    let parents: BTreeMap<i32, i32> = table.iter().map(|(pid, up, _)| (*pid, *up)).collect();
    let inside = |pid: i32| {
        let mut current = pid;
        for _ in 0..64 {
            if current == root {
                return true;
            }
            match parents.get(&current) {
                Some(up) if *up > 1 => current = *up,
                _ => return false,
            }
        }
        false
    };
    let pids: Vec<i32> = table
        .iter()
        .filter(|(pid, _, group)| *group == root || inside(*pid))
        .map(|(pid, _, _)| *pid)
        .collect();
    let bytes: u64 = pids.iter().map(|pid| footprint(*pid)).sum();
    (bytes >> 20, pids)
}

#[cfg(not(target_os = "macos"))]
pub fn footprint(_pid: i32) -> u64 {
    0
}

#[cfg(not(target_os = "macos"))]
pub fn tree_footprint(_root: i32) -> (u64, Vec<i32>) {
    (0, Vec::new())
}

pub fn managed() -> bool {
    cfg!(target_os = "macos")
        && !(std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true")
            && std::env::var("RUNNER_ENVIRONMENT").as_deref() == Ok("github-hosted"))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Memory {
    #[serde(default)]
    cpu_ticks: Option<[u32; 4]>,
    #[serde(default)]
    pub cpu_busy_fraction: Option<f64>,
    pub at: f64,
    pub available_gib: u64,
    pub pressure_free_percent: u8,
    pub swap_used_mib: f64,
    pub swap_total_mib: f64,
    pub pageouts: u64,
    pub swapins: u64,
    pub swapouts: u64,
    pub pageouts_per_second: f64,
    pub swapins_per_second: f64,
    pub swapouts_per_second: f64,
    pub window_seconds: f64,
    /// How long paging has stayed above the limits (seconds).
    #[serde(default)]
    pub hot_seconds: f64,
    /// Physical memory (GiB).
    #[serde(default)]
    pub total_gib: u64,
    /// Start of the current swap window and swap used then (0: none yet).
    #[serde(default)]
    pub swap_base_at: f64,
    #[serde(default)]
    pub swap_base_mib: f64,
    /// Swap growth over the last finished window, MiB per [`SWAP_WINDOW_SECONDS`].
    #[serde(default)]
    pub swap_growth_mib: f64,
}

impl Memory {
    pub fn paging(&self) -> bool {
        self.pageouts_per_second > 0. || self.swapouts_per_second > 0.
    }

    /// Swap grew by [`SWAP_GROWTH_MIB`] or more over the last window, or
    /// already has within the current one.
    pub fn swapping(&self) -> bool {
        if self.pressure_free_percent >= SWAP_HEADROOM_FREE_PERCENT {
            return false;
        }
        self.swap_grew()
    }

    fn swap_grew(&self) -> bool {
        let started = self.swap_base_at > 0.;
        let fresh = started && self.at - self.swap_base_at < 2. * SWAP_WINDOW_SECONDS;
        let current = started && self.swap_used_mib - self.swap_base_mib >= SWAP_GROWTH_MIB;
        current || (fresh && self.swap_growth_mib >= SWAP_GROWTH_MIB)
    }

    pub fn blocked(&self) -> Option<&'static str> {
        if self.pressure_free_percent < PRESSURE_FLOOR_PERCENT {
            Some("memory pressure (under 30% free)")
        } else if self.swapping() {
            Some("swap growing over 256 MiB in 5 minutes")
        } else if self.window_seconds == 0. {
            Some("sampling paging activity")
        } else if self.hot_seconds >= SUSTAINED_SECONDS {
            Some("sustained pageouts or swapouts")
        } else if self.paging() && self.pressure_free_percent < PAGING_HEADROOM_FREE_PERCENT {
            Some("paging without enough free memory")
        } else {
            None
        }
    }

    /// Free memory for one more `class` command: under its share of
    /// [`CLASSES`] (as macOS counts free memory), it waits.
    pub fn short_for(&self, class: &str) -> Option<&'static str> {
        // A device stays for minutes: it must fit without more swap, also where a
        // short command may still start (lead 24.12).
        if class == "sim" && self.swap_grew() {
            return Some("swap growing: a device does not fit");
        }
        let need = reserved_gib(class);
        let free = self
            .available_gib
            .max(self.total_gib * u64::from(self.pressure_free_percent) / 100);
        (need > 0 && free < need).then_some("not enough free memory for this class")
    }

    fn observe(&mut self, previous: Option<&Self>) {
        let Some(old) = previous else { return };
        // Swap growth is tracked across any gap between samples.
        self.swap_growth_mib = old.swap_growth_mib;
        if old.swap_base_at == 0. || self.swap_used_mib < old.swap_base_mib {
            // Shrinking swap is not swapping: restart the window and forget the
            // last one, or a slow drain would keep an old burst alive.
            (self.swap_base_at, self.swap_base_mib) = (self.at, self.swap_used_mib);
            self.swap_growth_mib = 0.;
        } else if self.at - old.swap_base_at >= SWAP_WINDOW_SECONDS {
            self.swap_growth_mib = (self.swap_used_mib - old.swap_base_mib) * SWAP_WINDOW_SECONDS
                / (self.at - old.swap_base_at);
            (self.swap_base_at, self.swap_base_mib) = (self.at, self.swap_used_mib);
        } else {
            (self.swap_base_at, self.swap_base_mib) = (old.swap_base_at, old.swap_base_mib);
        }
        let dt = self.at - old.at;
        if !(2.0..=30.0).contains(&dt) {
            return;
        }
        self.window_seconds = dt;
        self.cpu_busy_fraction = self.cpu_ticks.zip(old.cpu_ticks).and_then(|(new, old)| {
            let ticks = std::array::from_fn::<_, 4, _>(|i| new[i].wrapping_sub(old[i]));
            let total: u64 = ticks.iter().copied().map(u64::from).sum();
            (total > 0).then(|| 1.0 - f64::from(ticks[2]) / total as f64)
        });
        self.pageouts_per_second = self.pageouts.saturating_sub(old.pageouts) as f64 / dt;
        self.swapins_per_second = self.swapins.saturating_sub(old.swapins) as f64 / dt;
        self.swapouts_per_second = self.swapouts.saturating_sub(old.swapouts) as f64 / dt;
        let hot = self.pageouts_per_second > MAX_BACKGROUND_PAGING_PER_SECOND
            || self.swapouts_per_second > MAX_BACKGROUND_SWAPOUTS_PER_SECOND;
        self.hot_seconds = if hot { old.hot_seconds + dt } else { 0. };
    }
}

fn counter(stats: &str, key: &str) -> Option<u64> {
    stats
        .lines()
        .find_map(|line| line.strip_prefix(key))?
        .trim()
        .trim_end_matches('.')
        .parse()
        .ok()
}

fn swap(line: &str) -> Option<(f64, f64)> {
    let value = |key: &str| {
        let raw = line
            .split_once(key)?
            .1
            .trim_start()
            .strip_prefix('=')?
            .split_whitespace()
            .next()?;
        let n = raw.strip_suffix('M')?.parse::<f64>().ok()?;
        (n.is_finite() && n >= 0.0).then_some(n)
    };
    Some((value("used")?, value("total")?))
}

fn pressure(line: &str) -> Option<u8> {
    line.split_once("System-wide memory free percentage:")?
        .1
        .trim()
        .strip_suffix('%')?
        .parse()
        .ok()
        .filter(|n: &u8| *n <= 100)
}

fn output(path: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(path)
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Physical memory of this machine (GiB; 0 when unknown), read once.
pub fn total_gib() -> u64 {
    static TOTAL: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *TOTAL.get_or_init(|| {
        output("/usr/sbin/sysctl", &["-n", "hw.memsize"])
            .and_then(|text| text.trim().parse::<u64>().ok())
            .map_or(0, |bytes| bytes >> 30)
    })
}

#[cfg(target_os = "macos")]
fn cpu_ticks() -> Option<[u32; 4]> {
    static HOST: std::sync::OnceLock<libc::mach_port_t> = std::sync::OnceLock::new();
    #[allow(deprecated)]
    // SAFETY: the kernel host port is retained for the process lifetime.
    let host = *HOST.get_or_init(|| unsafe { libc::mach_host_self() });
    let mut ticks = [0u32; 4];
    let mut count = 4;
    // SAFETY: ticks has HOST_CPU_LOAD_INFO_COUNT integer slots.
    let status = unsafe {
        libc::host_statistics(
            host,
            libc::HOST_CPU_LOAD_INFO,
            ticks.as_mut_ptr().cast(),
            &mut count,
        )
    };
    (status == 0 && count == 4).then_some(ticks)
}

#[cfg(not(target_os = "macos"))]
fn cpu_ticks() -> Option<[u32; 4]> {
    None
}

/// The average of idle cores is taken over at least this long.
const IDLE_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);
/// A longer gap (the process was suspended) says nothing about now.
const IDLE_WINDOW_MAX: std::time::Duration = std::time::Duration::from_secs(15);

/// Cores of this Mac that stood idle on average over the last 10-15 seconds.
/// The load average counts every thread that wants to run, also a crowd of
/// short ones; this counts time in which a core had nothing to do.
#[derive(Default)]
pub struct IdleCores(std::collections::VecDeque<(std::time::Instant, [u32; 4])>);

impl IdleCores {
    /// Look at the counters; call it on every poll.
    pub fn look(&mut self) {
        if let Some(ticks) = cpu_ticks() {
            self.add(std::time::Instant::now(), ticks);
        }
    }

    fn add(&mut self, at: std::time::Instant, ticks: [u32; 4]) {
        self.0.push_back((at, ticks));
        // Keep one look that is old enough, and everything after it.
        while self
            .0
            .get(1)
            .is_some_and(|(second, _)| at.duration_since(*second) >= IDLE_WINDOW)
        {
            self.0.pop_front();
        }
    }

    /// None until the looks cover the window.
    pub fn average(&self, cpus: usize) -> Option<f64> {
        let ((from, old), (to, new)) = (self.0.front()?, self.0.back()?);
        if !(IDLE_WINDOW..=IDLE_WINDOW_MAX).contains(&to.duration_since(*from)) {
            return None;
        }
        let ticks = std::array::from_fn::<_, 4, _>(|i| u64::from(new[i].wrapping_sub(old[i])));
        let total: u64 = ticks.iter().sum();
        (total > 0).then(|| cpus as f64 * ticks[2] as f64 / total as f64)
    }
}

pub fn sample() -> Option<Memory> {
    if !managed() {
        return None;
    }
    let dir = crate::lanes::root();
    std::fs::create_dir_all(&dir).ok()?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("memory.guard"))
        .ok()?;
    // SAFETY: held through the read, sample and atomic replacement.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return None;
    }
    let at = crate::lanes::now();
    let path = dir.join("paging.sample");
    let previous: Option<Memory> = std::fs::read(&path)
        .ok()
        .and_then(|v| serde_json::from_slice(&v).ok());
    if previous
        .as_ref()
        .is_some_and(|p| (0.0..2.0).contains(&(at - p.at)))
    {
        return previous;
    }
    let (swap_used_mib, swap_total_mib) = output("/usr/sbin/sysctl", &["-n", "vm.swapusage"])
        .and_then(|line| swap(&line))
        .unwrap_or_default();
    let stats = output("/usr/bin/vm_stat", &[])?;
    let mut memory = Memory {
        cpu_ticks: cpu_ticks(),
        cpu_busy_fraction: None,
        at,
        swap_used_mib,
        swap_total_mib,
        pressure_free_percent: pressure(&output("/usr/bin/memory_pressure", &["-Q"])?)?,
        available_gib: crate::pool::vm_stat_available_gib(&stats).unwrap_or_default(),
        pageouts: counter(&stats, "Pageouts:")?,
        swapins: counter(&stats, "Swapins:")?,
        swapouts: counter(&stats, "Swapouts:")?,
        pageouts_per_second: 0.,
        swapins_per_second: 0.,
        swapouts_per_second: 0.,
        window_seconds: 0.,
        hot_seconds: 0.,
        total_gib: total_gib(),
        swap_base_at: 0.,
        swap_base_mib: 0.,
        swap_growth_mib: 0.,
    };
    memory.observe(previous.as_ref());
    let tmp = dir.join("memory.tmp");
    std::fs::write(&tmp, serde_json::to_vec(&memory).ok()?).ok()?;
    std::fs::rename(tmp, path).ok()?;
    Some(memory)
}

/// The memory admission (`Memory::blocked`) plus the free memory one more `class` command needs
/// (owner 20.12, hub 24836: lanes run as many at once as RAM holds).
pub fn blocked_for(priority: i32, class: &str) -> Option<&'static str> {
    if priority >= crate::lanes::RELEASE || !managed() {
        return None;
    }
    sample().map_or(Some("memory sample unavailable"), |m| {
        m.blocked().or_else(|| m.short_for(class))
    })
}

#[derive(Default, Debug, Serialize, Deserialize)]
pub struct Wait {
    pub count: i64,
    pub oldest_seconds: f64,
}
pub type Waits = BTreeMap<String, Wait>;

#[derive(Debug, Serialize, Deserialize)]
pub struct Status {
    #[serde(default)]
    pub host: String,
    pub memory: Option<Memory>,
    pub lanes: Waits,
}

pub fn status() -> Option<serde_json::Value> {
    if !managed() {
        return None;
    }
    let mut lanes = Waits::new();
    let now = crate::lanes::now();
    for state in crate::lanes::states() {
        for entry in state.waiting {
            let name = if entry.class.is_empty() {
                class(&state.lane, &entry.label)
            } else {
                &entry.class
            };
            let wait = lanes.entry(name.into()).or_default();
            wait.count += 1;
            wait.oldest_seconds = wait.oldest_seconds.max(now - entry.enqueued);
        }
    }
    serde_json::to_value(Status {
        host: crate::lanes::host(),
        memory: sample(),
        lanes,
    })
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_cores_are_an_average_over_ten_seconds() {
        let start = std::time::Instant::now();
        let at = |seconds| start + std::time::Duration::from_secs(seconds);
        let mut idle = IdleCores::default();
        assert_eq!(idle.average(11), None);
        // User, system, idle, nice: a quarter of the time idle, then none.
        idle.add(at(0), [u32::MAX - 100, 0, 0, 0]);
        idle.add(at(5), [274, 0, 125, 0]);
        assert_eq!(idle.average(11), None, "five seconds are too few");
        idle.add(at(10), [649, 0, 250, 0]);
        assert_eq!(idle.average(12), Some(3.0));
        idle.add(at(15), [1149, 0, 250, 0]);
        assert_eq!(
            idle.average(12),
            Some(1.5),
            "the first look left the window"
        );
        idle.add(at(20), [1649, 0, 250, 0]);
        assert_eq!(idle.average(12), Some(0.0));
        idle.add(at(60), [1649, 0, 9000, 0]);
        assert_eq!(idle.average(12), None, "a gap says nothing about now");
    }
    #[test]
    fn mac_samples_and_boundaries() {
        assert_eq!(
            swap("total = 14336.00M  used = 13343.75M free = 992.25M (encrypted)"),
            Some((13343.75, 14336.0))
        );
        assert_eq!(
            pressure("stats\nSystem-wide memory free percentage: 47%\n"),
            Some(47)
        );
        assert_eq!(pressure("missing"), None);
        assert_eq!(swap("total = 1M"), None);
        let mut m = Memory {
            cpu_ticks: Some([10, 10, 10, 10]),
            cpu_busy_fraction: None,
            at: 50.,
            available_gib: 4,
            pressure_free_percent: 40,
            swap_used_mib: 99.,
            swap_total_mib: 100.,
            pageouts: 123,
            swapins: 25,
            swapouts: 0,
            pageouts_per_second: 0.,
            swapins_per_second: 0.,
            swapouts_per_second: 0.,
            window_seconds: 0.,
            hot_seconds: 0.,
            total_gib: 18,
            swap_base_at: 0.,
            swap_base_mib: 0.,
            swap_growth_mib: 0.,
        };
        assert_eq!(
            counter("Pageouts:    123.\nSwapins: 25.", "Pageouts:"),
            Some(123)
        );
        // No window yet: wait for a second sample.
        assert!(m.blocked().is_some());
        let old = m.clone();
        m.at += 2.;
        m.swapins += 4;
        m.cpu_ticks = Some([20, 10, 40, 10]);
        m.observe(Some(&old));
        assert_eq!(m.swapins_per_second, 2.);
        assert_eq!(m.cpu_busy_fraction, Some(0.25));
        assert_eq!(m.blocked(), None);
        m.pressure_free_percent = 29;
        assert_eq!(m.blocked(), Some("memory pressure (under 30% free)"));
        m.pressure_free_percent = 40;
        {
            // Swap is judged by its growth over 5 minutes, not its size (21.12:
            // 1.9 GiB of old swap with 53% free stopped the pool).
            let mut m = m.clone();
            let step = |m: &mut Memory, seconds: f64, mib: f64| {
                let old = m.clone();
                m.at += seconds;
                m.swap_used_mib += mib;
                m.observe(Some(&old));
            };
            // A sample from before the swap window fields starts a window.
            m.swap_used_mib = 1900.;
            m.swap_base_at = 0.;
            step(&mut m, 2., 0.);
            assert_eq!(m.blocked(), None, "old swap alone does not block");
            for _ in 0..30 {
                step(&mut m, 10., 1.);
            }
            assert!(!m.swapping(), "slow growth is not swapping");
            step(&mut m, 10., 300.);
            assert_eq!(m.blocked(), Some("swap growing over 256 MiB in 5 minutes"));
            for _ in 0..30 {
                step(&mut m, 10., 0.);
            }
            assert!(m.swapping(), "the last window still counts");
            for _ in 0..31 {
                step(&mut m, 10., 0.);
            }
            assert!(!m.swapping(), "a quiet window clears it");
            step(&mut m, 10., 300.);
            assert!(m.swapping());
            for _ in 0..30 {
                step(&mut m, 10., 0.);
            }
            assert!(m.swapping(), "the burst window still counts");
            step(&mut m, 10., -1.);
            assert!(
                !m.swapping(),
                "swap shrinking below the window start clears it"
            );
            step(&mut m, 10., 300.);
            m.pressure_free_percent = 73;
            assert!(
                !m.swapping(),
                "half of memory free: idle pages, not pressure"
            );
            assert_eq!(m.short_for("cargo"), None);
            assert_eq!(
                m.short_for("sim"),
                Some("swap growing: a device does not fit")
            );
            m.swap_growth_mib = 0.;
            m.swap_base_mib = m.swap_used_mib;
            assert_eq!(m.short_for("sim"), None);
            m.swap_used_mib = 99.;
            // Lanes run as many at once as RAM holds: 31% of 18 GiB holds a cargo
            // command (4 GiB), not a Docker one (6 GiB).
            m.available_gib = 2;
            m.pressure_free_percent = 31;
            assert_eq!(m.short_for("cargo"), None);
            assert_eq!(
                m.short_for("docker"),
                Some("not enough free memory for this class")
            );
            assert_eq!(m.short_for("browser"), None);
            assert_eq!(m.short_for(""), None);
        }
        m.pressure_free_percent = 40;
        // 13.12: 1.9 pageouts/s with 61% free is a healthy Mac.
        m.pressure_free_percent = 61;
        m.available_gib = 3;
        m.pageouts += 4;
        m.observe(Some(&old));
        assert!(m.paging());
        assert_eq!(m.blocked(), None);
        // Paging with little free memory blocks (the pressure floor first).
        m.pressure_free_percent = 29;
        assert_eq!(m.blocked(), Some("memory pressure (under 30% free)"));
        m.pressure_free_percent = 61;
        // A burst above the limits is not pressure until it lasts a minute.
        let mut hot = m.clone();
        let mut previous = hot.clone();
        for _ in 0..5 {
            hot.at += 10.;
            hot.swapouts += 600;
            hot.observe(Some(&previous));
            previous = hot.clone();
        }
        assert_eq!(hot.hot_seconds, 50.);
        assert_eq!(hot.blocked(), None);
        hot.at += 10.;
        hot.swapouts += 600;
        hot.observe(Some(&previous));
        assert_eq!(hot.blocked(), Some("sustained pageouts or swapouts"));
        // It ends with the first quiet sample.
        let previous = hot.clone();
        hot.at += 10.;
        hot.observe(Some(&previous));
        assert_eq!(hot.hot_seconds, 0.);
        assert_eq!(hot.blocked(), None);
        assert_eq!(blocked_for(crate::lanes::RELEASE, ""), None);
    }
    #[test]
    fn wrapped_commands() {
        assert_eq!(class("heavy", "/usr/bin/env -u X /bin/cargo test"), "cargo");
        assert_eq!(class("heavy", "sh -c 'docker buildx build'"), "docker");
        assert_eq!(class("heavy", "xcrun swiftc -c"), "swift");
        assert_eq!(class("heavy", "bazel build"), "swift");
        assert_eq!(class("mac-xcode", "xcrun simctl boot"), "sim");
        assert_eq!(class("mac-sim", "axe"), "sim");
        assert_eq!(class("android-emu", "./gradlew test"), "sim");
        assert_eq!(reserved_gib("sim"), reserved_gib("swift"));
    }
}
