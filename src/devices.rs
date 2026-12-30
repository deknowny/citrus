//! Device pool: iOS simulators and Android emulators belong to Citrus.
//!
//! A fixed set of devices per kind (`citrus-iphone-1`, `citrus-android-1`, …) is
//! created once by `citrus device setup`. A command gets devices only by lease
//! (`citrus device run` / `citrus device hold`): Citrus takes the kind's lane
//! (`mac-sim` for simulators, `android-emu` for emulators), locks free devices,
//! erases them or restores a named state, boots them, runs the command with the
//! device ids in the environment and shuts them down afterwards. At most
//! `max_booted` devices of a platform run at once. Named states replace
//! per-scenario devices: a simulator state is an APFS clone of the device's data
//! directory, an emulator state is the emulator's own snapshot of that AVD.
//!
//! 17.12 the agents had created 11 named simulators (24 GiB) and kept 9 booted:
//! the host ran out of processes (fork failed) and disk.

use crate::protected::Protected;
use anyhow::{Context, Result, bail};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

pub const IOS_LANE: &str = "mac-sim";
pub const ANDROID_LANE: &str = "android-emu";
/// Set for Citrus's own simctl/avdmanager calls; the shim and hook let them pass.
pub const ADMIN_ENV: &str = "CITRUS_DEVICE_ADMIN";
/// Comma-separated ids of the devices the current command leases.
pub const LEASED_ENV: &str = "CITRUS_DEVICE_IDS";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Ios,
    Android,
}

/// One kind of pool device.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Kind {
    pub name: String,
    pub platform: Platform,
    pub count: usize,
    /// iOS: a CoreSimulator device type id; Android: an `avdmanager -d` device.
    pub device_type: String,
    /// iOS: runtime id (default: the newest available iOS runtime);
    /// Android: system image package (`system-images;android-36;google_apis;arm64-v8a`).
    #[serde(default)]
    pub image: Option<String>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Config {
    pub kinds: Vec<Kind>,
    /// Devices of a platform booted at once (each booted simulator is ~300 processes).
    pub max_booted_ios: usize,
    pub max_booted_android: usize,
    /// Saved states above this size go, least recently used first; protected
    /// ones (`crate::protected`) stay whatever the size.
    pub states_gib: u64,
}

fn kind(
    name: &str,
    platform: Platform,
    count: usize,
    device_type: &str,
    image: Option<&str>,
) -> Kind {
    Kind {
        name: name.into(),
        platform,
        count,
        device_type: device_type.into(),
        image: image.map(str::to_owned),
    }
}

fn android_image(api: u32) -> String {
    format!("system-images;android-{api};google_apis;arm64-v8a")
}

pub fn default_config() -> Config {
    let sim = "com.apple.CoreSimulator.SimDeviceType.";
    let mut kinds = vec![
        kind(
            "iphone",
            Platform::Ios,
            2,
            &format!("{sim}iPhone-17-Pro"),
            None,
        ),
        kind(
            "iphone-max",
            Platform::Ios,
            1,
            &format!("{sim}iPhone-17-Pro-Max"),
            None,
        ),
        kind(
            "ipad",
            Platform::Ios,
            1,
            &format!("{sim}iPad-Pro-13-inch-M5-12GB"),
            None,
        ),
        kind(
            "android",
            Platform::Android,
            2,
            "pixel_7",
            Some(&android_image(36)),
        ),
    ];
    for api in [31, 33, 34, 35] {
        kinds.push(kind(
            &format!("android-{api}"),
            Platform::Android,
            1,
            "pixel_7",
            Some(&android_image(api)),
        ));
    }
    Config {
        kinds,
        max_booted_ios: 2,
        max_booted_android: 2,
        states_gib: 12,
    }
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from)
}

fn config_path() -> PathBuf {
    home().join(".config/citrus/devices.json")
}

/// The defaults with `~/.config/citrus/devices.json` on top: its `kinds` replace
/// kinds of the same name and add new ones; limits override.
pub fn config() -> Config {
    let mut config = default_config();
    let Some(value) = std::fs::read_to_string(config_path())
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
    else {
        return config;
    };
    if let Some(kinds) = value.get("kinds").and_then(|kinds| kinds.as_array()) {
        for item in kinds {
            let Ok(item) = serde_json::from_value::<Kind>(item.clone()) else {
                continue;
            };
            match config.kinds.iter_mut().find(|kind| kind.name == item.name) {
                Some(existing) => *existing = item,
                None => config.kinds.push(item),
            }
        }
        config.kinds.retain(|kind| kind.count > 0);
    }
    for (key, slot) in [
        ("max_booted_ios", &mut config.max_booted_ios),
        ("max_booted_android", &mut config.max_booted_android),
    ] {
        if let Some(number) = value.get(key).and_then(serde_json::Value::as_u64) {
            *slot = number as usize;
        }
    }
    if let Some(number) = value.get("states_gib").and_then(serde_json::Value::as_u64) {
        config.states_gib = number;
    }
    config
}

pub fn device_name(kind: &str, index: usize) -> String {
    format!("citrus-{kind}-{index}")
}

/// The kind of a pool device name, if it is one.
pub fn pool_kind<'a>(config: &'a Config, name: &str) -> Option<&'a Kind> {
    config
        .kinds
        .iter()
        .find(|kind| (1..=kind.count).any(|index| device_name(&kind.name, index) == name))
}

fn state_root() -> PathBuf {
    if let Some(dir) = std::env::var_os("CITRUS_DEVICES_DIR").filter(|value| !value.is_empty()) {
        return PathBuf::from(dir);
    }
    home().join(".local/state/citrus/devices")
}

fn states_dir() -> PathBuf {
    home().join(".cache/citrus/device-states")
}

fn now() -> f64 {
    crate::lanes::now()
}

fn valid_state(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        bail!("state names are letters, digits, - and _ (up to 64): `{name}`");
    }
    Ok(())
}

// ---------------------------------------------------------------- tools

fn xcrun() -> Command {
    let mut command = Command::new("/usr/bin/xcrun");
    command.env(ADMIN_ENV, "1");
    command
}

fn simctl(args: &[&str]) -> Result<String> {
    let output = xcrun()
        .arg("simctl")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .context("xcrun simctl")?;
    if !output.status.success() {
        bail!(
            "simctl {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn android_sdk() -> PathBuf {
    std::env::var_os("ANDROID_HOME")
        .or_else(|| std::env::var_os("ANDROID_SDK_ROOT"))
        .filter(|value| !value.is_empty())
        .map_or_else(|| home().join("Library/Android/sdk"), PathBuf::from)
}

fn avd_home() -> PathBuf {
    std::env::var_os("ANDROID_AVD_HOME")
        .filter(|value| !value.is_empty())
        .map_or_else(|| home().join(".android/avd"), PathBuf::from)
}

fn adb(serial: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(android_sdk().join("platform-tools/adb"))
        .arg("-s")
        .arg(serial)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// A simulator as `simctl list devices -j` reports it.
#[derive(Debug, Clone)]
pub struct Sim {
    pub udid: String,
    pub name: String,
    pub state: String,
    pub device_type: String,
    pub runtime: String,
    pub data_path: PathBuf,
    pub available: bool,
}

pub fn parse_sims(text: &str) -> Vec<Sim> {
    let value: serde_json::Value = serde_json::from_str(text).unwrap_or_default();
    let mut found = Vec::new();
    let Some(devices) = value["devices"].as_object() else {
        return found;
    };
    for (runtime, list) in devices {
        for device in list.as_array().into_iter().flatten() {
            found.push(Sim {
                udid: device["udid"].as_str().unwrap_or_default().into(),
                name: device["name"].as_str().unwrap_or_default().into(),
                state: device["state"].as_str().unwrap_or_default().into(),
                device_type: device["deviceTypeIdentifier"]
                    .as_str()
                    .unwrap_or_default()
                    .into(),
                runtime: runtime.clone(),
                data_path: PathBuf::from(device["dataPath"].as_str().unwrap_or_default()),
                available: device["isAvailable"].as_bool().unwrap_or(true),
            });
        }
    }
    found
}

pub fn sims() -> Vec<Sim> {
    simctl(&["list", "devices", "-j"])
        .map(|text| parse_sims(&text))
        .unwrap_or_default()
}

/// The newest available iOS runtime id.
pub fn newest_ios_runtime() -> Option<String> {
    let text = simctl(&["list", "runtimes", "-j"]).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let mut best: Option<(Vec<u64>, String)> = None;
    for runtime in value["runtimes"].as_array().into_iter().flatten() {
        if runtime["platform"].as_str() != Some("iOS") || runtime["isAvailable"] == false {
            continue;
        }
        let version: Vec<u64> = runtime["version"]
            .as_str()
            .unwrap_or_default()
            .split('.')
            .filter_map(|part| part.parse().ok())
            .collect();
        let id = runtime["identifier"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        if best.as_ref().is_none_or(|(have, _)| version > *have) {
            best = Some((version, id));
        }
    }
    best.map(|(_, id)| id)
}

fn avds() -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(avd_home())
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.strip_suffix(".ini").map(str::to_owned)
        })
        .collect();
    names.sort();
    names
}

fn avd_dir(name: &str) -> PathBuf {
    avd_home().join(format!("{name}.avd"))
}

/// Console port of a pool emulator: stable per device, so its serial is too.
fn emulator_port(config: &Config, name: &str) -> u16 {
    let mut index = 0u16;
    for kind in config
        .kinds
        .iter()
        .filter(|kind| kind.platform == Platform::Android)
    {
        for number in 1..=kind.count {
            if device_name(&kind.name, number) == name {
                return 5580 + 2 * index;
            }
            index += 1;
        }
    }
    5580 + 2 * index
}

/// Pids of emulator processes started for an AVD.
fn emulator_pids(name: &str) -> Vec<i32> {
    let output = Command::new("/bin/ps")
        .args(["-axo", "pid=,command="])
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default();
    output
        .lines()
        .filter_map(|line| {
            let line = line.trim_start();
            let (pid, command) = line.split_once(' ')?;
            let words: Vec<&str> = command.split_whitespace().collect();
            let runs = words
                .first()
                .is_some_and(|word| word.contains("qemu-system") || word.ends_with("/emulator"))
                && words
                    .windows(2)
                    .any(|pair| pair[0] == "-avd" && pair[1] == name);
            if runs { pid.parse().ok() } else { None }
        })
        .collect()
}

// ---------------------------------------------------------------- leases

/// Who holds a pool device (`<state>/<device>.json`).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Holder {
    pub device: String,
    pub kind: String,
    pub id: String,
    pub pid: i64,
    pub since: f64,
    pub label: String,
    pub cwd: String,
    #[serde(default)]
    pub state: Option<String>,
    /// The agent session that took the lease (none: a person or a plain script).
    #[serde(default)]
    pub session: Option<String>,
}

/// The agent session this command runs in.
fn session() -> Option<String> {
    ["CLAUDE_CODE_SESSION_ID", "CODEX_THREAD_ID"]
        .into_iter()
        .find_map(|name| std::env::var(name).ok().filter(|id| !id.is_empty()))
}

/// Whether `caller` may drive the device of this lease at once. Only another known
/// session is kept out: a lease or a caller without one is not guessed about.
fn drives(holder: &Holder, caller: Option<&str>) -> bool {
    match (holder.session.as_deref(), caller) {
        (Some(owner), Some(caller)) => owner == caller,
        _ => true,
    }
}

fn lock_path(device: &str) -> PathBuf {
    state_root().join(format!("{device}.lock"))
}

fn holder_path(device: &str) -> PathBuf {
    state_root().join(format!("{device}.json"))
}

fn release_path(device: &str) -> PathBuf {
    state_root().join(format!("{device}.release"))
}

fn try_lock(device: &str) -> Option<File> {
    let _ = std::fs::create_dir_all(state_root());
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path(device))
        .ok()?;
    // SAFETY: flock on a descriptor this function owns.
    (unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0).then_some(file)
}

/// The device's holder when its lock is held now (a stale record is ignored).
pub fn holder(device: &str) -> Option<Holder> {
    if let Some(file) = try_lock(device) {
        drop(file);
        return None;
    }
    std::fs::read_to_string(holder_path(device))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .or_else(|| {
            Some(Holder {
                device: device.into(),
                ..Holder::default()
            })
        })
}

struct Lease {
    device: String,
    kind: Kind,
    /// Simulator udid or emulator serial.
    id: String,
    _lock: File,
    emulator: Option<std::process::Child>,
}

fn pool_devices(config: &Config, platform: &Platform) -> Vec<String> {
    config
        .kinds
        .iter()
        .filter(|kind| &kind.platform == platform)
        .flat_map(|kind| (1..=kind.count).map(|index| device_name(&kind.name, index)))
        .collect()
}

fn held_count(config: &Config, platform: &Platform) -> usize {
    pool_devices(config, platform)
        .iter()
        .filter(|device| holder(device).is_some())
        .count()
}

/// Android states are emulator snapshots of one AVD: prefer the AVD that has it.
fn has_android_state(device: &str, state: &str) -> bool {
    avd_dir(device).join("snapshots").join(state).is_dir()
}

/// Saved states a clean boot of this AVD would destroy: without the snapshot of
/// its first clean boot it starts with `-wipe-data`, and the disk half of every
/// snapshot lives in the data image that option recreates.
fn lost_by_clean_boot(snapshots: &Path) -> Vec<String> {
    if snapshots.join(CLEAN_SNAPSHOT).is_dir() {
        return Vec::new();
    }
    let mut names: Vec<String> = std::fs::read_dir(snapshots)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name != "default_boot")
        .collect();
    names.sort();
    names
}

fn refuse_wipe(device: &str) -> Result<()> {
    let lost = lost_by_clean_boot(&avd_dir(device).join("snapshots"));
    if !lost.is_empty() {
        bail!(
            "{device} has no `{CLEAN_SNAPSHOT}` snapshot: a clean boot would wipe its data and \
             the saved states with it ({}). Lease it with --state or --keep",
            lost.join(", ")
        );
    }
    Ok(())
}

fn platform_lock(platform: &Platform) -> Option<File> {
    let _ = std::fs::create_dir_all(state_root());
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(state_root().join(format!("{platform:?}.choose").to_lowercase()))
        .ok()?;
    // SAFETY: flock on a descriptor this function owns; released on drop.
    (unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0).then_some(file)
}

static SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_signal(signal: libc::c_int) {
    SIGNAL.store(signal, Ordering::SeqCst);
}

fn stopping() -> bool {
    SIGNAL.load(Ordering::SeqCst) != 0
}

/// Wait for `count` free devices of `kind` within the platform's booted limit.
fn acquire(
    config: &Config,
    kind: &Kind,
    count: usize,
    state: Option<&str>,
    keep: bool,
    label: &str,
) -> Result<Vec<(String, File)>> {
    let max = match kind.platform {
        Platform::Ios => config.max_booted_ios,
        Platform::Android => config.max_booted_android,
    };
    if count == 0 || count > kind.count || count > max {
        bail!(
            "{count} × {} asked; the pool has {} of this kind and boots at most {max} {:?} devices at once",
            kind.name,
            kind.count,
            kind.platform
        );
    }
    if kind.platform == Platform::Android
        && let Some(state) = state
        && !(1..=kind.count).any(|index| has_android_state(&device_name(&kind.name, index), state))
    {
        bail!(
            "no {} emulator has the state `{state}` (citrus device list); save it with --save-state first",
            kind.name
        );
    }
    let started = Instant::now();
    let mut said = false;
    loop {
        if stopping() {
            bail!("stopped while waiting for a device");
        }
        let mut candidates: Vec<String> = (1..=kind.count)
            .map(|index| device_name(&kind.name, index))
            .collect();
        if kind.platform == Platform::Android && !keep {
            // Devices a clean boot would rob of their saved states are not for it.
            let mut refused = None;
            candidates.retain(|device| {
                if state.is_some_and(|state| has_android_state(device, state)) {
                    return true;
                }
                match refuse_wipe(device) {
                    Ok(()) => true,
                    Err(error) => {
                        refused = Some(error);
                        false
                    }
                }
            });
            if candidates.len() < count
                && let Some(error) = refused
            {
                return Err(error);
            }
        }
        if kind.platform == Platform::Android
            && let Some(state) = state
        {
            candidates.sort_by_key(|device| !has_android_state(device, state));
        }
        // An app of a saved state opens only on the phone the state was saved on.
        let home = state
            .filter(|_| kind.platform == Platform::Ios)
            .and_then(|state| state_home(&ios_state_dir(&kind.name, state)));
        if let Some(home) = &home {
            candidates.sort_by_key(|device| device != home);
        }
        // One chooser per platform at a time: two lanes leasing at once stay within `max`.
        let _choosing = platform_lock(&kind.platform);
        let room = max.saturating_sub(held_count(config, &kind.platform));
        if room >= count {
            let mut taken = Vec::new();
            let offered = candidates.clone();
            for device in candidates {
                if taken.len() == count {
                    break;
                }
                if kind.platform == Platform::Android
                    && taken.is_empty()
                    && let Some(state) = state
                    && !has_android_state(&device, state)
                {
                    continue;
                }
                if let Some(lock) = try_lock(&device) {
                    taken.push((device, lock));
                }
            }
            if taken.len() == count {
                shadow_device(&kind.name, &offered, &taken[0].0);
                if let (Some(state), Some(home)) = (state, &home) {
                    // `None`: the phone is not in the pool any more.
                    let busy = offered
                        .contains(home)
                        .then(|| holder(home).map(|holder| holder.label).unwrap_or_default());
                    for (device, _) in taken.iter().filter(|(device, _)| device != home) {
                        eprintln!("{}", away_from_home(state, home, device, busy.as_deref()));
                    }
                }
                return Ok(taken);
            }
        }
        if !said {
            eprintln!(
                "citrus device: waiting for {count} × {} ({label}); `citrus device list` shows the holders",
                kind.name
            );
            said = true;
        }
        if started.elapsed() > Duration::from_secs(3 * 3600) {
            bail!("no free {} for 3 h", kind.name);
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// Shadow of the kernel's device rule: which of `offered` it leases.
fn shadow_device(kind: &str, offered: &[String], taken: &str) {
    let held: std::collections::BTreeSet<String> = offered
        .iter()
        .filter(|device| *device != taken && holder(device).is_some())
        .cloned()
        .collect();
    let Some(kernel) = crate::shadow::guarded(|| crate::kernel::asks::device(kind, offered, &held))
    else {
        return;
    };
    crate::shadow::record(
        "device",
        &serde_json::json!(taken),
        &serde_json::json!(kernel),
        None,
        serde_json::json!({"kind": kind, "offered": offered, "held": held}),
    );
}

fn write_holder(holder: &Holder) {
    let path = holder_path(&holder.device);
    let temporary = path.with_extension(format!("json.{}", std::process::id()));
    if let Ok(text) = serde_json::to_string_pretty(holder)
        && std::fs::write(&temporary, text).is_ok()
    {
        let _ = std::fs::rename(&temporary, &path);
    }
}

// ---------------------------------------------------------------- iOS

fn find_sim<'a>(sims: &'a [Sim], name: &str) -> Option<&'a Sim> {
    sims.iter().find(|sim| sim.name == name && sim.available)
}

fn sim_shutdown(udid: &str) {
    let _ = simctl(&["shutdown", udid]);
}

/// Copy a directory tree as APFS clones (no extra space until either side changes).
fn clone_tree(from: &Path, to: &Path) -> Result<()> {
    let output = Command::new("/bin/cp")
        .arg("-cR")
        .arg(from)
        .arg(to)
        .stdin(Stdio::null())
        .output()
        .context("cp -cR")?;
    if output.status.success() {
        return Ok(());
    }
    // The system keeps some caches of a simulator unreadable (locationd's
    // locScoreInfo on macOS 27): a state without them is still the state.
    let errors = String::from_utf8_lossy(&output.stderr);
    let caches_only = to.is_dir()
        && errors
            .lines()
            .filter(|line| !line.trim().is_empty())
            .all(|line| {
                line.contains("/Library/Caches/") && line.ends_with("Operation not permitted")
            });
    if !caches_only {
        bail!(
            "cp -cR {} {} failed: {}",
            from.display(),
            to.display(),
            errors.trim()
        );
    }
    Ok(())
}

fn ios_state_dir(kind: &str, state: &str) -> PathBuf {
    states_dir().join(kind).join(state)
}

fn prepare_ios(sim: &Sim, kind: &Kind, state: Option<&str>, keep: bool) -> Result<()> {
    sim_shutdown(&sim.udid);
    match state {
        Some(state) => {
            let saved = ios_state_dir(&kind.name, state).join("data");
            if !saved.is_dir() {
                bail!(
                    "no saved state `{state}` for {} (citrus device list)",
                    kind.name
                );
            }
            let old = sim
                .data_path
                .with_extension(format!("old-{}", std::process::id()));
            if sim.data_path.exists() {
                std::fs::rename(&sim.data_path, &old).context("move the device data aside")?;
            }
            if let Err(error) = clone_tree(&saved, &sim.data_path) {
                let _ = std::fs::remove_dir_all(&sim.data_path);
                let _ = std::fs::rename(&old, &sim.data_path);
                return Err(error);
            }
            let _ = std::fs::remove_dir_all(&old);
            touch_state(&ios_state_dir(&kind.name, state));
        }
        None if keep => {}
        None => {
            simctl(&["erase", &sim.udid])?;
        }
    }
    simctl(&["boot", &sim.udid]).or_else(|error| {
        // Already booted is fine.
        if error.to_string().contains("current state: Booted") {
            Ok(String::new())
        } else {
            Err(error)
        }
    })?;
    simctl(&["bootstatus", &sim.udid, "-b"])?;
    Ok(())
}

fn save_ios(sim: &Sim, kind: &Kind, state: &str) -> Result<u64> {
    sim_shutdown(&sim.udid);
    let target = ios_state_dir(&kind.name, state);
    let temporary = target.with_extension(format!("new-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temporary);
    std::fs::create_dir_all(&temporary)?;
    clone_tree(&sim.data_path, &temporary.join("data"))?;
    let meta = serde_json::json!({
        "kind": kind.name,
        "runtime": sim.runtime,
        "device_type": sim.device_type,
        "saved": now(),
        "from": sim.name,
    });
    std::fs::write(
        temporary.join("meta.json"),
        serde_json::to_string_pretty(&meta)?,
    )?;
    let _ = std::fs::remove_dir_all(&target);
    std::fs::rename(&temporary, &target)?;
    touch_state(&target);
    Ok(crate::hygiene::size(&target))
}

/// The phone a saved simulator state came from; an old one does not say.
fn state_home(state: &Path) -> Option<String> {
    let text = std::fs::read_to_string(state.join("meta.json")).ok()?;
    let meta: serde_json::Value = serde_json::from_str(&text).ok()?;
    Some(meta["from"].as_str()?.to_owned())
}

/// 29.12: a state restored on another phone opened no app: iOS looks for it at the container
/// path of the phone the state came from.
fn away_from_home(state: &str, home: &str, device: &str, busy: Option<&str>) -> String {
    let (why, wait) = match busy {
        Some("") => ("busy".to_owned(), format!(", or wait for {home}")),
        Some(label) => (format!("busy ({label})"), format!(", or wait for {home}")),
        None => ("not in the pool any more".to_owned(), String::new()),
    };
    format!(
        "citrus device: state {state} was saved on {home}, which is {why}; it starts on {device}. \
         An installed app may not open there: install the same build again{wait}"
    )
}

fn touch_state(dir: &Path) {
    let _ = std::fs::write(dir.join("used"), format!("{}", now()));
}

// ---------------------------------------------------------------- Android

/// The AVD as its first clean boot left it. A clean lease loads it: `-wipe-data`
/// would also drop the AVD's snapshots, the saved states with them.
const CLEAN_SNAPSHOT: &str = "citrus-clean";

fn start_emulator(
    config: &Config,
    device: &str,
    state: Option<&str>,
    keep: bool,
) -> Result<(String, std::process::Child)> {
    if state.is_none() && !keep {
        refuse_wipe(device)?;
    }
    for pid in emulator_pids(device) {
        // SAFETY: a stray emulator of a pool AVD this lease now owns.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    let port = emulator_port(config, device);
    let serial = format!("emulator-{port}");
    let mut command = Command::new(android_sdk().join("emulator/emulator"));
    command
        .args(["-avd", device, "-port", &port.to_string()])
        .args([
            "-no-window",
            "-no-audio",
            "-no-boot-anim",
            "-no-snapshot-save",
        ])
        .args(["-gpu", "swiftshader_indirect"]);
    match state {
        Some(state) => {
            command.args(["-snapshot", state]);
        }
        None if keep => {
            command.arg("-no-snapshot-load");
        }
        None if has_android_state(device, CLEAN_SNAPSHOT) => {
            command.args(["-snapshot", CLEAN_SNAPSHOT]);
        }
        None => {
            command.args(["-no-snapshot-load", "-wipe-data"]);
        }
    }
    let make_clean = state.is_none() && !keep && !has_android_state(device, CLEAN_SNAPSHOT);
    let log = File::create(state_root().join(format!("{device}.emulator.log")))?;
    let child = command
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()
        .context("start the Android emulator")?;
    let mut child = child;
    let started = Instant::now();
    loop {
        if stopping() {
            let _ = child.kill();
            bail!("stopped while {device} booted");
        }
        if let Ok(Some(status)) = child.try_wait() {
            bail!(
                "the emulator {device} exited ({status}); log {}",
                state_root()
                    .join(format!("{device}.emulator.log"))
                    .display()
            );
        }
        if adb(&serial, &["shell", "getprop", "sys.boot_completed"])
            .is_some_and(|out| out.trim() == "1")
        {
            // Shared storage mounts a little after the boot completes.
            let mounted = Instant::now();
            while mounted.elapsed() < Duration::from_secs(60)
                && adb(&serial, &["shell", "test -d /sdcard/Android && echo ok"])
                    .is_none_or(|out| out.trim() != "ok")
            {
                std::thread::sleep(Duration::from_secs(1));
            }
            if make_clean && let Err(error) = save_android(&serial, device, CLEAN_SNAPSHOT) {
                eprintln!("citrus: {device}: {error:#}");
            }
            return Ok((serial, child));
        }
        if started.elapsed() > Duration::from_secs(600) {
            let _ = child.kill();
            bail!("{device} did not boot in 10 min");
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn stop_emulator(serial: &str, child: &mut std::process::Child) {
    let _ = adb(serial, &["emu", "kill"]);
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(30) {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn save_android(serial: &str, device: &str, state: &str) -> Result<u64> {
    if adb(serial, &["emu", "avd", "snapshot", "save", state]).is_none() {
        bail!("the emulator did not save the snapshot `{state}`");
    }
    let dir = avd_dir(device).join("snapshots").join(state);
    touch_state(&dir);
    Ok(crate::hygiene::size(&dir))
}

// ---------------------------------------------------------------- run

/// What `citrus device run` / `hold` were asked.
#[derive(Debug, Clone)]
pub struct RunRequest {
    pub kind: String,
    pub count: usize,
    pub state: Option<String>,
    pub save_state: Option<String>,
    /// Do not erase: the device as the last lease left it.
    pub keep: bool,
    pub lane: Option<String>,
    pub priority: i32,
    pub label: Option<String>,
    /// Empty: hold the devices for `minutes` (or until `citrus device release`).
    pub command: Vec<String>,
    pub minutes: u64,
}

/// The lane a kind leases in unless asked otherwise.
pub fn default_lane(platform: &Platform) -> &'static str {
    match platform {
        Platform::Ios => IOS_LANE,
        Platform::Android => ANDROID_LANE,
    }
}

fn lanes_held() -> Vec<String> {
    std::env::var("CITRUS_LANE")
        .unwrap_or_default()
        .split(',')
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Lease devices (taking the lane first), run, give them back. `raw` is this
/// process's own arguments: outside the lane Citrus runs itself in it.
pub fn run(request: &RunRequest, raw: &[String]) -> Result<i32> {
    let config = config();
    let Some(kind) = config
        .kinds
        .iter()
        .find(|kind| kind.name == request.kind)
        .cloned()
    else {
        bail!(
            "no device kind `{}`; kinds: {}",
            request.kind,
            config
                .kinds
                .iter()
                .map(|kind| kind.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    };
    if let Some(state) = request.state.as_deref() {
        valid_state(state)?;
    }
    if let Some(state) = request.save_state.as_deref() {
        valid_state(state)?;
    }
    if kind.platform == Platform::Ios && !cfg!(target_os = "macos") {
        bail!("simulators run only on the Mac");
    }
    let lane = request
        .lane
        .clone()
        .unwrap_or_else(|| default_lane(&kind.platform).to_owned());
    let label = request.label.clone().unwrap_or_else(|| {
        if request.command.is_empty() {
            format!("device hold {}", kind.name)
        } else {
            format!("device {}: {}", kind.name, request.command.join(" "))
        }
    });
    if !lanes_held().contains(&lane) {
        let exe = std::env::current_exe().context("own executable")?;
        let mut command = vec![exe.to_string_lossy().into_owned()];
        command.extend(raw.iter().cloned());
        return crate::lanes::run(&crate::lanes::Request {
            lane: &lane,
            priority: request.priority,
            label: Some(&label),
            command: &command,
            quiet: false,
            perf: false,
            exclusive: false,
            device: true,
            disk: Default::default(),
        });
    }
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: the handler only stores the signal number.
        unsafe { libc::signal(signal, on_signal as *const () as libc::sighandler_t) };
    }
    let locks = acquire(
        &config,
        &kind,
        request.count,
        request.state.as_deref(),
        request.keep,
        &label,
    )?;
    let id = format!("{}-{}", crate::lanes::host(), std::process::id());
    let cwd = std::env::current_dir()
        .map(|dir| dir.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut leases: Vec<Lease> = Vec::new();
    for (device, lock) in locks {
        let _ = std::fs::remove_file(release_path(&device));
        write_holder(&Holder {
            device: device.clone(),
            kind: kind.name.clone(),
            id: id.clone(),
            pid: i64::from(std::process::id()),
            since: now(),
            label: label.clone(),
            cwd: cwd.clone(),
            state: request.state.clone(),
            session: session(),
        });
        leases.push(Lease {
            device,
            kind: kind.clone(),
            id: String::new(),
            _lock: lock,
            emulator: None,
        });
    }
    let outcome = run_leased(&config, request, &mut leases);
    for lease in &mut leases {
        match (&kind.platform, lease.emulator.as_mut()) {
            (Platform::Android, Some(child)) => stop_emulator(&lease.id, child),
            (Platform::Ios, _) if !lease.id.is_empty() => sim_shutdown(&lease.id),
            _ => {}
        }
        let _ = std::fs::remove_file(holder_path(&lease.device));
        let _ = std::fs::remove_file(release_path(&lease.device));
    }
    outcome
}

fn run_leased(config: &Config, request: &RunRequest, leases: &mut [Lease]) -> Result<i32> {
    let platform = leases[0].kind.platform.clone();
    let all = if platform == Platform::Ios {
        sims()
    } else {
        Vec::new()
    };
    for lease in leases.iter_mut() {
        match platform {
            Platform::Ios => {
                let sim = find_sim(&all, &lease.device).with_context(|| {
                    format!("{} is missing: run `citrus device setup`", lease.device)
                })?;
                prepare_ios(sim, &lease.kind, request.state.as_deref(), request.keep)?;
                lease.id = sim.udid.clone();
            }
            Platform::Android => {
                if !avd_dir(&lease.device).is_dir() {
                    bail!("{} is missing: run `citrus device setup`", lease.device);
                }
                let state = request
                    .state
                    .as_deref()
                    .filter(|state| has_android_state(&lease.device, state));
                let (serial, child) = start_emulator(config, &lease.device, state, request.keep)?;
                if let Some(state) = state {
                    touch_state(&avd_dir(&lease.device).join("snapshots").join(state));
                }
                lease.id = serial;
                lease.emulator = Some(child);
            }
        }
        println!("ready {} {} {}", lease.kind.name, lease.device, lease.id);
    }
    let _ = std::io::stdout().flush();
    let ids: Vec<String> = leases.iter().map(|lease| lease.id.clone()).collect();
    let code = if request.command.is_empty() {
        hold(leases, request.minutes)
    } else {
        let argv = shell_argv(&request.command);
        let mut command = Command::new(&argv[0]);
        command.args(&argv[1..]).env(LEASED_ENV, ids.join(","));
        match platform {
            Platform::Ios => {
                command
                    .env("CITRUS_DEVICE_UDID", &ids[0])
                    .env("SIMULATOR_UDID", &ids[0]);
            }
            Platform::Android => {
                command.env("ANDROID_SERIAL", &ids[0]);
            }
        }
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = command.spawn().context("start the command")?;
        loop {
            if let Some(status) = child.try_wait()? {
                use std::os::unix::process::ExitStatusExt;
                break status.code().unwrap_or(128 + status.signal().unwrap_or(0));
            }
            if stopping() {
                // SAFETY: the command's own process group.
                unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGTERM) };
                std::thread::sleep(Duration::from_secs(2));
                // SAFETY: as above.
                unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
                let _ = child.wait();
                break 128 + SIGNAL.load(Ordering::SeqCst);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    if code == 0
        && let Some(state) = request.save_state.as_deref()
    {
        if leases.len() != 1 {
            bail!("--save-state needs a single device (--count 1)");
        }
        let lease = &leases[0];
        let bytes = match platform {
            Platform::Ios => {
                let sim = sims()
                    .into_iter()
                    .find(|sim| sim.udid == lease.id)
                    .context("the leased simulator vanished")?;
                save_ios(&sim, &lease.kind, state)?
            }
            Platform::Android => save_android(&lease.id, &lease.device, state)?,
        };
        println!(
            "saved state {state} of {} ({:.1} GiB)",
            lease.kind.name,
            bytes as f64 / (1u64 << 30) as f64
        );
    }
    Ok(code)
}

fn shell_argv(command: &[String]) -> Vec<String> {
    match command {
        [line] if line.contains(char::is_whitespace) && !Path::new(line).is_file() => {
            vec!["/bin/sh".into(), "-c".into(), line.clone()]
        }
        _ => command.to_vec(),
    }
}

/// Keep the devices until the minutes run out or `citrus device release`.
fn hold(leases: &[Lease], minutes: u64) -> i32 {
    println!(
        "holding {} for up to {minutes} min; give back with `citrus device release {}`",
        leases
            .iter()
            .map(|lease| lease.device.as_str())
            .collect::<Vec<_>>()
            .join(" "),
        leases[0].device
    );
    let _ = std::io::stdout().flush();
    let end = Instant::now() + Duration::from_secs(minutes * 60);
    while Instant::now() < end {
        if stopping() {
            return 128 + SIGNAL.load(Ordering::SeqCst);
        }
        if leases
            .iter()
            .any(|lease| release_path(&lease.device).exists())
        {
            return 0;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    0
}

/// End a hold: the holder saves `--save-state` (if asked) and shuts the devices down.
pub fn release(devices: &[String]) -> Result<i32> {
    let mut code = 0;
    for device in devices {
        match holder(device) {
            Some(holder) => {
                std::fs::write(release_path(device), format!("{}", now()))?;
                println!(
                    "released {device} (held by {} since {:.0} s)",
                    holder.label,
                    now() - holder.since
                );
            }
            None => {
                println!("{device} is not held");
                code = 1;
            }
        }
    }
    Ok(code)
}

/// Is `id` (a udid, an emulator serial, a pool device name, or `booted`) leased now
/// by the session that asks? The lease of another session is not: its command waits in the
/// lane. `booted` names whatever runs, so every leased device must be the caller's.
pub fn leased(id: &str) -> bool {
    let config = config();
    let mut devices = pool_devices(&config, &Platform::Ios);
    devices.extend(pool_devices(&config, &Platform::Android));
    let caller = session();
    let holders: Vec<Holder> = devices.iter().filter_map(|device| holder(device)).collect();
    if id == "booted" {
        return !holders.is_empty() && holders.iter().all(|h| drives(h, caller.as_deref()));
    }
    let held: Vec<String> = holders
        .into_iter()
        .filter(|holder| drives(holder, caller.as_deref()))
        .map(|holder| holder.device)
        .collect();
    if held.is_empty() {
        return false;
    }
    if held.iter().any(|device| device == id) {
        return true;
    }
    if id.starts_with("emulator-") {
        return held
            .iter()
            .any(|device| format!("emulator-{}", emulator_port(&config, device)) == id);
    }
    let all = sims();
    held.iter()
        .any(|device| find_sim(&all, device).is_some_and(|sim| sim.udid == id))
}

// ---------------------------------------------------------------- setup, list, migrate, gc

/// Create the missing pool devices; existing ones stay as they are.
pub fn setup(only: Option<&str>) -> Result<i32> {
    let config = config();
    let all = if cfg!(target_os = "macos") {
        sims()
    } else {
        Vec::new()
    };
    let runtime = newest_ios_runtime();
    let present = avds();
    let mut code = 0;
    for kind in config
        .kinds
        .iter()
        .filter(|kind| only.is_none_or(|name| name == kind.name))
    {
        for index in 1..=kind.count {
            let name = device_name(&kind.name, index);
            match kind.platform {
                Platform::Ios => {
                    if !cfg!(target_os = "macos") || find_sim(&all, &name).is_some() {
                        continue;
                    }
                    let Some(runtime) = kind.image.clone().or_else(|| runtime.clone()) else {
                        println!("{name}: no iOS runtime installed");
                        code = 1;
                        continue;
                    };
                    match simctl(&["create", &name, &kind.device_type, &runtime]) {
                        Ok(udid) => println!("created {name} {}", udid.trim()),
                        Err(error) => {
                            println!("{name}: {error}");
                            code = 1;
                        }
                    }
                }
                Platform::Android => {
                    if present.contains(&name) {
                        continue;
                    }
                    let image = kind.image.clone().unwrap_or_else(|| android_image(36));
                    let sysdir = android_sdk().join(image.replace(';', "/"));
                    if !sysdir.is_dir() {
                        println!(
                            "{name}: system image {image} is not installed (sdkmanager \"{image}\"); skipped"
                        );
                        continue;
                    }
                    match create_avd(&name, &image, &kind.device_type) {
                        Ok(()) => println!("created {name} ({image})"),
                        Err(error) => {
                            println!("{name}: {error:#}");
                            code = 1;
                        }
                    }
                }
            }
        }
    }
    Ok(code)
}

/// An AVD written directly (avdmanager needs a Java runtime the Mac does not have):
/// the emulator fills the data partition from the system image on first boot.
fn create_avd(name: &str, image: &str, device: &str) -> Result<()> {
    let parts: Vec<&str> = image.split(';').collect();
    let [_, target, tag, abi] = parts[..] else {
        bail!("system image `{image}`: expected system-images;android-N;tag;abi");
    };
    let dir = avd_dir(name);
    std::fs::create_dir_all(&dir)?;
    let (width, height, density) = match device {
        "pixel_5" => (1080, 2340, 440),
        "pixel_6" => (1080, 2400, 420),
        _ => (1080, 2400, 420),
    };
    let config = format!(
        "AvdId={name}\navd.ini.displayname={name}\navd.ini.encoding=UTF-8\nPlayStore.enabled=no\nabi.type={abi}\n\
         hw.cpu.arch={arch}\nhw.cpu.ncore=2\nhw.device.manufacturer=Google\nhw.device.name={device}\n\
         hw.lcd.width={width}\nhw.lcd.height={height}\nhw.lcd.density={density}\nhw.keyboard=yes\n\
         hw.ramSize=2048\nhw.camera.back=none\nhw.camera.front=none\nhw.gpu.enabled=yes\nhw.gpu.mode=swiftshader_indirect\n\
         disk.dataPartition.size=4G\nfastboot.forceColdBoot=no\nfastboot.forceFastBoot=no\n\
         image.sysdir.1=system-images/{target}/{tag}/{abi}/\ntag.id={tag}\ntag.display=Google APIs\ntarget={target}\n\
         sdcard.size=128M\nshowDeviceFrame=no\n",
        arch = if abi.starts_with("arm64") {
            "arm64"
        } else {
            "x86_64"
        },
    );
    std::fs::write(dir.join("config.ini"), config)?;
    std::fs::write(
        avd_home().join(format!("{name}.ini")),
        format!(
            "avd.ini.encoding=UTF-8\npath={}\npath.rel=avd/{name}.avd\ntarget={target}\n",
            dir.display()
        ),
    )?;
    Ok(())
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DeviceRow {
    pub name: String,
    pub kind: Option<String>,
    pub platform: Platform,
    pub id: String,
    pub booted: bool,
    pub bytes: u64,
    pub holder: Option<Holder>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct StateRow {
    pub kind: String,
    pub name: String,
    pub device: Option<String>,
    pub bytes: u64,
    pub used: f64,
    pub path: PathBuf,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Inventory {
    pub pool: Vec<DeviceRow>,
    /// Simulators and AVDs outside the pool (to migrate).
    pub foreign: Vec<DeviceRow>,
    pub states: Vec<StateRow>,
    pub max_booted_ios: usize,
    pub max_booted_android: usize,
    pub states_gib: u64,
}

fn used_at(dir: &Path) -> f64 {
    std::fs::read_to_string(dir.join("used"))
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .or_else(|| {
            std::fs::metadata(dir)
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|elapsed| elapsed.as_secs_f64())
        })
        .unwrap_or(0.0)
}

pub fn states(config: &Config) -> Vec<StateRow> {
    let mut found = Vec::new();
    for kind in &config.kinds {
        match kind.platform {
            Platform::Ios => {
                let dir = states_dir().join(&kind.name);
                for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                    let path = entry.path();
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if !path.join("data").is_dir() {
                        continue;
                    }
                    found.push(StateRow {
                        kind: kind.name.clone(),
                        name,
                        device: None,
                        bytes: crate::hygiene::size(&path),
                        used: used_at(&path),
                        path,
                    });
                }
            }
            Platform::Android => {
                for index in 1..=kind.count {
                    let device = device_name(&kind.name, index);
                    let dir = avd_dir(&device).join("snapshots");
                    for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                        let name = entry.file_name().to_string_lossy().into_owned();
                        if name == "default_boot"
                            || name == CLEAN_SNAPSHOT
                            || !entry.path().is_dir()
                        {
                            continue;
                        }
                        let path = entry.path();
                        found.push(StateRow {
                            kind: kind.name.clone(),
                            name,
                            device: Some(device.clone()),
                            bytes: crate::hygiene::size(&path),
                            used: used_at(&path),
                            path,
                        });
                    }
                }
            }
        }
    }
    found
}

pub fn inventory(sizes: bool) -> Inventory {
    let config = config();
    let mut pool = Vec::new();
    let mut foreign = Vec::new();
    if cfg!(target_os = "macos") {
        for sim in sims().into_iter().filter(|sim| sim.available) {
            let kind = pool_kind(&config, &sim.name).map(|kind| kind.name.clone());
            let row = DeviceRow {
                holder: kind.as_ref().and_then(|_| holder(&sim.name)),
                name: sim.name.clone(),
                kind: kind.clone(),
                platform: Platform::Ios,
                id: sim.udid.clone(),
                booted: sim.state == "Booted",
                bytes: if sizes {
                    sim.data_path.parent().map_or(0, crate::hygiene::size)
                } else {
                    0
                },
            };
            if kind.is_some() {
                pool.push(row)
            } else {
                foreign.push(row)
            }
        }
    }
    for name in avds() {
        let kind = pool_kind(&config, &name).map(|kind| kind.name.clone());
        let row = DeviceRow {
            holder: kind.as_ref().and_then(|_| holder(&name)),
            booted: !emulator_pids(&name).is_empty(),
            id: if kind.is_some() {
                format!("emulator-{}", emulator_port(&config, &name))
            } else {
                String::new()
            },
            bytes: if sizes {
                crate::hygiene::size(&avd_dir(&name))
            } else {
                0
            },
            name,
            kind: kind.clone(),
            platform: Platform::Android,
        };
        if kind.is_some() {
            pool.push(row)
        } else {
            foreign.push(row)
        }
    }
    Inventory {
        states: states(&config),
        pool,
        foreign,
        max_booted_ios: config.max_booted_ios,
        max_booted_android: config.max_booted_android,
        states_gib: config.states_gib,
    }
}

fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64)
}

pub fn print_inventory(inventory: &Inventory) {
    let config = config();
    println!(
        "pool (boots at most {} simulators and {} emulators at once):",
        inventory.max_booted_ios, inventory.max_booted_android
    );
    for kind in &config.kinds {
        let rows: Vec<&DeviceRow> = inventory
            .pool
            .iter()
            .filter(|row| row.kind.as_deref() == Some(&kind.name))
            .collect();
        let missing = kind.count.saturating_sub(rows.len());
        println!(
            "  {:<11} {} × {}{}",
            kind.name,
            kind.count,
            kind.device_type.rsplit('.').next().unwrap_or_default(),
            if missing > 0 {
                format!("  ({missing} missing: citrus device setup)")
            } else {
                String::new()
            }
        );
        for row in rows {
            let held = row.holder.as_ref().map_or(String::new(), |holder| {
                format!(
                    "  held by {} (pid {}, {:.0} min)",
                    holder.label,
                    holder.pid,
                    (now() - holder.since) / 60.0
                )
            });
            println!(
                "    {:<20} {:<38} {}{}",
                row.name,
                row.id,
                if row.booted { "booted" } else { "off" },
                held
            );
        }
    }
    if !inventory.states.is_empty() {
        let total: u64 = inventory.states.iter().map(|state| state.bytes).sum();
        println!(
            "states ({} of {} GiB cap):",
            gib(total),
            inventory.states_gib
        );
        for state in &inventory.states {
            println!(
                "  {:<11} {:<24} {:>9}  used {:.1} d ago{}",
                state.kind,
                state.name,
                gib(state.bytes),
                (now() - state.used) / 86400.0,
                state
                    .device
                    .as_ref()
                    .map_or(String::new(), |device| format!("  on {device}"))
            );
        }
    }
    if !inventory.foreign.is_empty() {
        println!("outside the pool (citrus device migrate removes them):");
        for row in &inventory.foreign {
            println!(
                "  {:<9} {:<32} {}{}",
                format!("{:?}", row.platform).to_lowercase(),
                row.name,
                if row.booted { "booted" } else { "off" },
                if row.bytes > 0 {
                    format!("  {}", gib(row.bytes))
                } else {
                    String::new()
                }
            );
        }
    }
}

/// Remove simulators and AVDs outside the pool. Booted ones stay unless `force`
/// (someone may be using one now); `keep` names stay always.
pub fn migrate(apply: bool, force: bool, keep: &[String]) -> Result<i32> {
    let protected = Protected::load()?;
    let inventory = inventory(true);
    let mut freed = 0;
    let mut skipped = 0;
    for row in &inventory.foreign {
        if keep.iter().any(|name| name == &row.name) {
            println!("keep     {}", row.name);
            continue;
        }
        let safe = match row.platform {
            Platform::Ios => protected.simulator(&row.name),
            Platform::Android => protected.covers(&avd_dir(&row.name)),
        };
        if safe {
            println!("protected {} (~/.config/citrus/protected-paths)", row.name);
            continue;
        }
        if row.booted && !force {
            println!(
                "booted   {} (in use? --force shuts it down and removes it)",
                row.name
            );
            skipped += 1;
            continue;
        }
        if !apply {
            println!(
                "would remove {} {} ({})",
                format!("{:?}", row.platform).to_lowercase(),
                row.name,
                gib(row.bytes)
            );
            freed += row.bytes;
            continue;
        }
        let removed = match row.platform {
            Platform::Ios => {
                sim_shutdown(&row.id);
                simctl(&["delete", &row.id]).is_ok()
            }
            Platform::Android => {
                for pid in emulator_pids(&row.name) {
                    // SAFETY: the emulator of an AVD being removed on request.
                    unsafe { libc::kill(pid, libc::SIGTERM) };
                }
                std::thread::sleep(Duration::from_secs(1));
                std::fs::remove_dir_all(avd_dir(&row.name)).is_ok()
                    && std::fs::remove_file(avd_home().join(format!("{}.ini", row.name))).is_ok()
            }
        };
        if removed {
            freed += row.bytes;
            println!("removed  {} ({})", row.name, gib(row.bytes));
        } else {
            println!("failed   {}", row.name);
            skipped += 1;
        }
    }
    if apply {
        delete_unavailable(&protected);
    }
    println!(
        "{} {}; {skipped} left",
        if apply { "freed" } else { "would free" },
        gib(freed)
    );
    Ok(if skipped > 0 { 1 } else { 0 })
}

/// Simulators whose runtime is gone, except the protected ones.
fn delete_unavailable(protected: &Protected) {
    if !cfg!(target_os = "macos") {
        return;
    }
    for sim in sims() {
        if !sim.available && !protected.simulator(&sim.name) {
            let _ = simctl(&["delete", &sim.udid]);
        }
    }
}

/// States to drop so the rest fit `cap` bytes: least recently used first.
/// Protected states count towards the total and are never dropped.
pub fn over_cap(states: &[StateRow], cap: u64, protected: &Protected) -> Vec<usize> {
    let mut order: Vec<usize> = (0..states.len()).collect();
    order.sort_by(|a, b| states[*a].used.total_cmp(&states[*b].used));
    let mut total: u64 = states.iter().map(|state| state.bytes).sum();
    let mut drop = Vec::new();
    for index in order {
        if total <= cap {
            break;
        }
        if protected.covers(&states[index].path) {
            continue;
        }
        total -= states[index].bytes;
        drop.push(index);
    }
    drop
}

/// Shut down pool devices nobody holds, drop states over the cap (LRU) and
/// unavailable simulators, except the protected ones: without a readable list
/// nothing is deleted. Run by `citrus disk --trim` and `citrus device gc`.
pub fn gc(quiet: bool) -> u64 {
    let config = config();
    let mut freed = 0;
    let inventory = inventory(false);
    for row in inventory
        .pool
        .iter()
        .filter(|row| row.booted && row.holder.is_none())
    {
        match row.platform {
            Platform::Ios => sim_shutdown(&row.id),
            Platform::Android => {
                let _ = adb(&row.id, &["emu", "kill"]);
            }
        }
        if !quiet {
            println!("shut down {} (booted, not leased)", row.name);
        }
    }
    let protected = match Protected::load() {
        Ok(protected) => protected,
        Err(error) => {
            eprintln!("citrus device: no saved state or simulator deleted: {error:#}");
            return freed;
        }
    };
    let states = inventory.states;
    for index in over_cap(&states, config.states_gib << 30, &protected) {
        let state = &states[index];
        if let Some(device) = &state.device
            && holder(device).is_some()
        {
            continue;
        }
        if std::fs::remove_dir_all(&state.path).is_ok() {
            freed += state.bytes;
            if !quiet {
                println!(
                    "dropped state {} {} ({}, least recently used)",
                    state.kind,
                    state.name,
                    gib(state.bytes)
                );
            }
        }
    }
    delete_unavailable(&protected);
    freed
}

// ---------------------------------------------------------------- hook

/// A device command an agent must not run itself: creating, cloning, booting,
/// erasing or deleting a simulator, creating an AVD or starting an emulator.
pub fn unmanaged(command: &str) -> Option<String> {
    if command.contains("citrus device") || command.contains(ADMIN_ENV) {
        return None;
    }
    let command = without_patterns(&crate::lanes::without_written_text(command));
    for segment in command.split([';', '|', '&', '(', ')', '`', '\n', '{', '}']) {
        let words: Vec<&str> = segment
            .split_whitespace()
            .map(|word| word.trim_matches(|c| c == '"' || c == '\''))
            .collect();
        for (index, word) in words.iter().enumerate() {
            let base = word.rsplit('/').next().unwrap_or(word);
            let next = words.get(index + 1).copied().unwrap_or_default();
            if base == "simctl" && matches!(next, "create" | "clone" | "boot" | "erase" | "delete")
            {
                return Some(format!("simctl {next}"));
            }
            if base == "avdmanager"
                && words[index + 1..]
                    .iter()
                    .any(|word| *word == "create" || *word == "delete")
            {
                return Some("avdmanager".into());
            }
            if base == "emulator"
                && words[index + 1..]
                    .iter()
                    .any(|word| *word == "-avd" || word.starts_with('@'))
            {
                return Some("emulator -avd".into());
            }
        }
    }
    None
}

/// A command that only shuts down, erases or deletes simulators: it starts none and needs next
/// to no memory. Anything else in it, or anything the shell expands, and it is not one.
pub fn only_clears(argv: &[String]) -> bool {
    let line = match argv {
        [shell, flag, script]
            if matches!(
                shell.rsplit('/').next(),
                Some("sh" | "bash" | "zsh" | "dash")
            ) && matches!(flag.as_str(), "-c" | "-lc") =>
        {
            script.clone()
        }
        _ => argv.join(" "),
    };
    if line.contains(['`', '$', '(', '<']) {
        return false;
    }
    let line = line.replace("2>&1", " ");
    let mut clears = false;
    for segment in line.split([';', '|', '&', '\n']) {
        let words: Vec<&str> = segment.split_whitespace().collect();
        let words = match words[..] {
            [first, ref rest @ ..] if first.rsplit('/').next() == Some("xcrun") => rest,
            ref all => all,
        };
        match words {
            [] | ["true" | "echo" | "sleep", ..] => {}
            [tool, "shutdown" | "erase" | "delete", ..]
                if tool.rsplit('/').next() == Some("simctl") =>
            {
                clears = true;
            }
            _ => return false,
        }
    }
    clears
}

/// The command line without the quoted arguments of `grep` and `pgrep`: a
/// pattern starts nothing (24-25.12: three searches for a boot were refused).
/// One the shell expands first (`"$(…)"`) stays, and so does one of several
/// lines: an apostrophe in a comment may only look like the start of a quote.
fn without_patterns(command: &str) -> String {
    let mut out = String::with_capacity(command.len());
    // Where the current simple command begins in `out`.
    let mut start = 0;
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        out.push(c);
        match c {
            ';' | '|' | '&' | '(' | ')' | '`' | '\n' | '{' | '}' => start = out.len(),
            '\\' => out.extend(chars.next()),
            '"' | '\'' => {
                let mut text = String::new();
                let mut closed = false;
                while let Some(next) = chars.next() {
                    if next == c {
                        closed = true;
                        break;
                    }
                    text.push(next);
                    if c == '"' && next == '\\' {
                        text.extend(chars.next());
                    }
                }
                let search = matches!(
                    out[start..].split_whitespace().next(),
                    Some("grep" | "egrep" | "fgrep" | "pgrep")
                );
                let expands = c == '"' && (text.contains("$(") || text.contains('`'));
                if !search || !closed || expands || text.contains('\n') {
                    out.push_str(&text);
                }
                if closed {
                    out.push(c);
                }
            }
            _ => {}
        }
    }
    out
}

pub fn refusal(what: &str) -> String {
    format!(
        "{what}: simulators and emulators belong to the Citrus device pool (no own devices, at most a few booted at once). Instead:\n  citrus device run --kind iphone [--state NAME] [--save-state NAME] -- '<command using $CITRUS_DEVICE_UDID>'\n  citrus device hold --kind iphone --minutes 15   # in the background; prints `ready <kind> <device> <udid>`; then citrus device release <device>\n  kinds: iphone, iphone-max, ipad, android (ANDROID_SERIAL), android-31/33/34/35; `citrus device list` shows the pool and states"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_names_map_back_to_kinds() {
        let config = default_config();
        assert_eq!(
            pool_kind(&config, "citrus-iphone-2").map(|kind| kind.name.as_str()),
            Some("iphone")
        );
        assert_eq!(pool_kind(&config, "citrus-iphone-3"), None);
        assert_eq!(
            pool_kind(&config, "citrus-android-31-1").map(|kind| kind.name.as_str()),
            Some("android-31")
        );
        assert_eq!(pool_kind(&config, "Preview-A-1712"), None);
    }

    #[test]
    fn emulator_ports_are_stable_and_distinct() {
        let config = default_config();
        let ports: Vec<u16> = pool_devices(&config, &Platform::Android)
            .iter()
            .map(|device| emulator_port(&config, device))
            .collect();
        assert_eq!(ports[0], 5580);
        assert_eq!(ports[1], 5582);
        let mut unique = ports.clone();
        unique.dedup();
        assert_eq!(unique.len(), ports.len());
    }

    #[test]
    fn a_search_for_a_device_command_is_not_one() {
        for search in [
            r#"ps -axo args | grep -E "cargo|emulator -avd|qemu" | grep -v grep"#,
            r#"uptime; pgrep -fl "isess.py|simctl boot|launchd_sim" | head"#,
            "grep -n 'xcrun simctl boot' notes.sh",
            r#"grep "a \" b|simctl boot" x"#,
        ] {
            assert_eq!(unmanaged(search), None, "{search}");
        }
        for command in [
            r#"grep -q "x" y && xcrun simctl boot 1"#,
            r#"grep "x|y" z; "xcrun" simctl boot 1"#,
            r#"grep "$(xcrun simctl boot 1)" z"#,
            r#"bash -c "xcrun simctl boot 1""#,
            r#"echo "xcrun simctl boot 1" | sh"#,
            "grep x y\nxcrun simctl boot 1",
            "grep x y # don't\nls 'a'\nxcrun simctl boot 1\nls 'b'",
            r#"grep \" x; xcrun simctl boot 1; echo \""#,
            r#"grep "never closed; simctl boot 1"#,
        ] {
            assert_eq!(
                unmanaged(command).as_deref(),
                Some("simctl boot"),
                "{command}"
            );
        }
    }

    #[test]
    fn unmanaged_device_commands_are_found() {
        assert_eq!(
            unmanaged("xcrun simctl create foo com.apple.X").as_deref(),
            Some("simctl create")
        );
        assert_eq!(
            unmanaged("xcrun simctl boot 1234").as_deref(),
            Some("simctl boot")
        );
        assert_eq!(
            unmanaged("cd x && xcrun simctl clone A B").as_deref(),
            Some("simctl clone")
        );
        assert_eq!(
            unmanaged("~/Library/Android/sdk/emulator/emulator -avd rel31 -no-window").as_deref(),
            Some("emulator -avd")
        );
        assert_eq!(
            unmanaged("avdmanager create avd -n x -k y").as_deref(),
            Some("avdmanager")
        );
        assert_eq!(unmanaged("xcrun simctl install booted App.app"), None);
        assert_eq!(unmanaged("xcrun simctl list devices"), None);
        assert_eq!(
            unmanaged("citrus device run --kind iphone -- 'xcrun simctl boot x'"),
            None
        );
        assert_eq!(unmanaged("adb -s emulator-5580 shell getprop"), None);
    }

    #[test]
    fn a_command_that_only_clears_simulators_is_told_apart() {
        let clears = |words: &[&str]| {
            only_clears(
                &words
                    .iter()
                    .map(|word| (*word).to_owned())
                    .collect::<Vec<_>>(),
            )
        };
        for words in [
            &["xcrun", "simctl", "erase", "A-B"][..],
            &["/usr/bin/xcrun", "simctl", "delete", "unavailable"],
            &[
                "sh",
                "-c",
                "xcrun simctl shutdown A 2>&1 || true; xcrun simctl erase A && echo done",
            ],
            &[
                "/bin/zsh",
                "-lc",
                "xcrun simctl shutdown A\nsleep 2\nxcrun simctl erase A",
            ],
        ] {
            assert!(clears(words), "{words:?}");
        }
        for words in [
            &["xcrun", "simctl", "boot", "A"][..],
            &["sh", "-c", "xcrun simctl erase A; xcrun simctl boot A"],
            &["sh", "-c", "xcrun simctl erase A && ./gate.sh"],
            &["sh", "-c", "xcrun simctl erase $(./gate.sh)"],
            &["sh", "-c", "xcrun simctl erase A > /tmp/log; swift test"],
            &["python3", "erase.py", "simctl", "erase"],
            &["sh", "-c", "echo simctl erase"],
            &["true"],
            &[],
        ] {
            assert!(!clears(words), "{words:?}");
        }
    }

    #[test]
    fn a_saved_state_knows_its_phone_and_says_when_it_starts_on_another() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(state_home(dir.path()), None, "no meta.json");
        std::fs::write(dir.path().join("meta.json"), r#"{"kind":"iphone"}"#).unwrap();
        assert_eq!(state_home(dir.path()), None, "an old state");
        std::fs::write(
            dir.path().join("meta.json"),
            r#"{"kind":"iphone","from":"citrus-iphone-2"}"#,
        )
        .unwrap();
        assert_eq!(state_home(dir.path()).as_deref(), Some("citrus-iphone-2"));
        let said = away_from_home("signed-in", "phone-2", "phone-1", Some("calls gate"));
        assert!(
            said.contains("phone-2, which is busy (calls gate)"),
            "{said}"
        );
        assert!(said.ends_with("again, or wait for phone-2"), "{said}");
        let gone = away_from_home("signed-in", "phone-9", "phone-1", None);
        assert!(gone.contains("not in the pool"), "{gone}");
        assert!(gone.ends_with("install the same build again"), "{gone}");
    }

    #[test]
    fn states_over_cap_go_least_recently_used_first() {
        let row = |name: &str, gib: u64, used: f64| StateRow {
            kind: "iphone".into(),
            name: name.into(),
            device: None,
            bytes: gib << 30,
            used,
            path: PathBuf::from(name),
        };
        let states = vec![
            row("new", 4, 300.0),
            row("old", 4, 100.0),
            row("mid", 4, 200.0),
        ];
        let none = Protected::default();
        assert_eq!(over_cap(&states, 12 << 30, &none), Vec::<usize>::new());
        assert_eq!(over_cap(&states, 8 << 30, &none), vec![1]);
        assert_eq!(over_cap(&states, 3 << 30, &none), vec![1, 2, 0]);
    }

    #[test]
    fn a_protected_state_stays_over_the_cap() {
        let row = |name: &str, used: f64| StateRow {
            kind: "iphone".into(),
            name: name.into(),
            device: None,
            bytes: 4 << 30,
            used,
            path: Path::new("/home/me/states").join(name),
        };
        let states = vec![row("login", 100.0), row("probe", 200.0)];
        let one = Protected::parse("states/login", Path::new("/home/me")).unwrap();
        assert_eq!(over_cap(&states, 4 << 30, &one), vec![1]);
        assert_eq!(over_cap(&states, 0, &one), vec![1]);
        let all = Protected::parse("states", Path::new("/home/me")).unwrap();
        assert_eq!(over_cap(&states, 0, &all), Vec::<usize>::new());
    }

    #[test]
    fn a_clean_boot_that_would_wipe_saved_states_is_told_apart() {
        let dir = tempfile::tempdir().unwrap();
        let lost = || lost_by_clean_boot(dir.path());
        assert_eq!(lost(), Vec::<String>::new());
        std::fs::create_dir(dir.path().join("default_boot")).unwrap();
        assert_eq!(lost(), Vec::<String>::new());
        std::fs::create_dir(dir.path().join("login")).unwrap();
        assert_eq!(lost(), vec!["login".to_owned()]);
        std::fs::create_dir(dir.path().join(CLEAN_SNAPSHOT)).unwrap();
        assert_eq!(lost(), Vec::<String>::new());
    }

    #[test]
    fn only_the_session_of_a_lease_drives_its_device_at_once() {
        let of = |session: Option<&str>| Holder {
            session: session.map(str::to_owned),
            ..Holder::default()
        };
        assert!(drives(&of(Some("a")), Some("a")));
        assert!(!drives(&of(Some("a")), Some("b")));
        // A person at the terminal, a lease written by an older Citrus.
        assert!(drives(&of(Some("a")), None));
        assert!(drives(&of(None), Some("b")));
        let old = r#"{"device":"citrus-ipad-1","kind":"ipad","id":"X","pid":1,"since":1.0,"label":"l","cwd":"/"}"#;
        assert_eq!(serde_json::from_str::<Holder>(old).unwrap().session, None);
    }

    #[test]
    fn simulator_list_parses() {
        let text = r#"{"devices":{"com.apple.CoreSimulator.SimRuntime.iOS-27-2":[{"udid":"U1","name":"citrus-iphone-1","state":"Booted","deviceTypeIdentifier":"com.apple.CoreSimulator.SimDeviceType.iPhone-17-Pro","dataPath":"/x/U1/data","isAvailable":true}]}}"#;
        let sims = parse_sims(text);
        assert_eq!(sims.len(), 1);
        assert_eq!(sims[0].udid, "U1");
        assert_eq!(sims[0].state, "Booted");
        assert_eq!(sims[0].data_path, PathBuf::from("/x/U1/data"));
        assert!(sims[0].runtime.ends_with("iOS-27-2"));
    }

    #[test]
    fn state_names_are_plain() {
        assert!(valid_state("demo-login_ru").is_ok());
        assert!(valid_state("../x").is_err());
        assert!(valid_state("").is_err());
    }
}
