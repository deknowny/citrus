//! `citrus lane book`: lanes kept for one task at a set time.
//!
//! On 24.12 the night's plan (calls, simulators, a render) lived in one
//! session's notes. A benchmark that had not read them took the whole Mac in
//! the middle of it, and an empty reservation held the Xcode lane for a copy
//! that never started. A booking is read by the lanes themselves: a command
//! that is not part of it waits while it is open, and does not start shortly
//! before it when it usually runs longer than the time left. A booking nobody
//! used in its first minutes lapses.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};

use crate::lanes::now;
use crate::sched::DiskLimits;

pub const MAX_MINUTES: u32 = 120;
/// Unused this long after its start, a booking is over.
const LAPSE_SECONDS: f64 = 600.0;
/// How long a command nobody has seen yet is taken to run.
const UNKNOWN_SECONDS: f64 = 600.0;
/// Its commands run with this set to the booking's id, or from its directory.
pub const ID_ENV: &str = "CITRUS_BOOKING";
/// How the note of a command that waits for a booking starts.
pub const NOTE: &str = "booked";

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Booking {
    pub id: String,
    pub label: String,
    pub lanes: Vec<String>,
    /// Commands from this directory belong to the booking (empty: by id only).
    pub dir: String,
    /// Start by the clock; with `after`, not before this.
    pub at: f64,
    /// Starts when this booking is over.
    pub after: Option<String>,
    pub minutes: u32,
    /// When its first command started.
    pub used: Option<f64>,
    /// Ended by hand.
    pub ended: Option<f64>,
    /// `--disk-free` and `--disk-stop` of its commands that name none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_free: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_stop: Option<u64>,
}

/// A booking with its times worked out.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Shown {
    #[serde(flatten)]
    pub booking: Booking,
    pub start: f64,
    pub end: f64,
}

fn end(booking: &Booking, start: f64, at: f64) -> f64 {
    let full = start + f64::from(booking.minutes) * 60.0;
    if let Some(ended) = booking.ended {
        return ended.min(full);
    }
    if booking.used.is_none() && at >= start + LAPSE_SECONDS {
        return full.min(start + LAPSE_SECONDS);
    }
    full
}

/// Start and end of every booking; one that follows another moves with it.
/// `after` names an earlier booking (`add` sees to it), so one pass is enough.
fn schedule(bookings: &[Booking], at: f64) -> Vec<Shown> {
    let mut shown: Vec<Shown> = Vec::new();
    for booking in bookings {
        let before = booking
            .after
            .as_ref()
            .and_then(|id| shown.iter().find(|other| other.booking.id == *id))
            .map_or(booking.at, |other| other.end);
        let start = before.max(booking.at);
        shown.push(Shown {
            end: end(booking, start, at),
            booking: booking.clone(),
            start,
        });
    }
    shown
}

fn belongs(booking: &Booking, id: Option<&str>, cwd: &str) -> bool {
    id == Some(booking.id.as_str())
        || (!booking.dir.is_empty() && Path::new(cwd).starts_with(&booking.dir))
}

/// Why a command that usually runs `expected` seconds may not start now.
fn blocked(
    shown: &[Shown],
    lane: &str,
    id: Option<&str>,
    cwd: &str,
    expected: f64,
    at: f64,
) -> Option<String> {
    let mut covering = shown
        .iter()
        .filter(|b| b.booking.lanes.iter().any(|name| name == lane) && at < b.end);
    // Its own open booking admits a command whatever else is planned.
    if covering
        .clone()
        .any(|b| at >= b.start && belongs(&b.booking, id, cwd))
    {
        return None;
    }
    let first = covering.find(|b| {
        !belongs(&b.booking, id, cwd) && (at >= b.start || at + expected.max(0.0) > b.start)
    })?;
    Some(if at >= first.start {
        format!(
            "{NOTE} until {}: {} ({})",
            clock(first.end),
            first.booking.label,
            first.booking.id
        )
    } else {
        format!(
            "{NOTE} from {}: {} ({}); this usually runs {:.0} min",
            clock(first.start),
            first.booking.label,
            first.booking.id,
            (expected / 60.0).ceil()
        )
    })
}

fn path() -> PathBuf {
    // Not `.json`: every such file beside the lanes is read as a lane's queue.
    crate::lanes::root().join("bookings.list")
}

fn read(path: &Path) -> Result<Vec<Booking>> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).with_context(|| format!("read {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

/// Change the list under its lock; bookings over for a day leave it.
fn change<T>(path: &Path, edit: impl FnOnce(&mut Vec<Booking>) -> Result<T>) -> Result<T> {
    std::fs::create_dir_all(path.parent().context("no directory for bookings")?)?;
    let lock = std::fs::File::create(path.with_extension("lock"))?;
    lock.lock()?;
    let mut bookings = read(path)?;
    let result = edit(&mut bookings)?;
    let at = now();
    let shown = schedule(&bookings, at);
    let last = shown.iter().map(|b| b.end).fold(0.0, f64::max);
    if at > last + 86_400.0 {
        // Only a finished plan goes: a later booking may follow an earlier one.
        bookings.clear();
    }
    let part = path.with_extension("part");
    std::fs::write(&part, serde_json::to_vec(&bookings)?)?;
    std::fs::rename(&part, path)?;
    Ok(result)
}

/// The bookings that are not over.
pub fn open() -> Result<Vec<Shown>> {
    let at = now();
    Ok(schedule(&read(&path())?, at)
        .into_iter()
        .filter(|b| at < b.end)
        .collect())
}

/// Why the lane command must wait for a booking. A list that cannot be read
/// stops nothing: a plan is not worth a standing machine.
pub fn blocks(lane: &str, cwd: &str, expected: f64) -> Option<String> {
    let set = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    if set("CITRUS_POOL_RUN") || set("CITRUS_LANE") {
        return None;
    }
    let shown = open().ok()?;
    let id = std::env::var(ID_ENV).ok();
    blocked(&shown, lane, id.as_deref(), cwd, expected, now())
}

/// The disk limits of a command that names none, and the booking they are of:
/// by id at any time, by directory while the booking is open.
fn limits(
    shown: &[Shown],
    lane: &str,
    id: Option<&str>,
    cwd: &str,
    at: f64,
) -> Option<(DiskLimits, String)> {
    shown
        .iter()
        .filter(|b| at < b.end && b.booking.lanes.iter().any(|name| name == lane))
        .filter(|b| id == Some(b.booking.id.as_str()) || at >= b.start)
        .find(|b| belongs(&b.booking, id, cwd))
        .and_then(|b| {
            let limits = DiskLimits::new(b.booking.disk_free, b.booking.disk_stop).ok()?;
            limits.any().then(|| (limits, b.booking.id.clone()))
        })
}

/// `--disk-free` and `--disk-stop` from the booking of this command. Inside a
/// lane or a pool job a wait for disk would hold them: there are none.
pub fn disk_limits(lane: &str, cwd: &str) -> Option<(DiskLimits, String)> {
    let set = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    if set("CITRUS_POOL_RUN") || set("CITRUS_LANE") {
        return None;
    }
    let id = std::env::var(ID_ENV).ok();
    limits(&open().ok()?, lane, id.as_deref(), cwd, now())
}

/// A command starts in `lane`: its own open booking is used from now on.
pub fn started(lane: &str, cwd: &str) {
    let id = std::env::var(ID_ENV).ok();
    let at = now();
    let mine = |b: &Shown| {
        at >= b.start
            && b.booking.used.is_none()
            && b.booking.lanes.iter().any(|name| name == lane)
            && belongs(&b.booking, id.as_deref(), cwd)
    };
    let Ok(shown) = open() else { return };
    let ids: Vec<&str> = shown
        .iter()
        .filter(|b| mine(b))
        .map(|b| b.booking.id.as_str())
        .collect();
    if ids.is_empty() {
        return;
    }
    let _ = change(&path(), |bookings| {
        for booking in bookings.iter_mut().filter(|b| ids.contains(&&*b.id)) {
            booking.used = Some(at);
        }
        Ok(())
    });
}

/// How long `label` usually runs in `lane`: the longest of its last ten runs.
pub fn expected(history: &[crate::lanes::Finished], lane: &str, label: &str) -> f64 {
    history
        .iter()
        .rev()
        .filter(|run| run.lane == lane && run.label == label && run.run > 0.0)
        .take(10)
        .map(|run| run.run)
        .reduce(f64::max)
        .unwrap_or(UNKNOWN_SECONDS)
}

pub struct New<'a> {
    pub lanes: &'a [String],
    /// `HH:MM` (the next one), `+MINUTES`, or nothing for now.
    pub at: Option<&'a str>,
    pub after: Option<&'a str>,
    pub minutes: u32,
    pub label: &'a str,
    pub dir: Option<&'a Path>,
    pub disk_free: Option<u64>,
    pub disk_stop: Option<u64>,
}

pub fn add(new: &New) -> Result<Shown> {
    if new.lanes.is_empty() {
        bail!("say which lanes: citrus lane book mac-sim heavy --at 07:05 --minutes 30 --label …");
    }
    if !(1..=MAX_MINUTES).contains(&new.minutes) {
        bail!("a booking takes 1 to {MAX_MINUTES} minutes; chain longer work with --after");
    }
    if new.label.trim().is_empty() {
        bail!("say what for: the others see the label while they wait");
    }
    DiskLimits::new(new.disk_free, new.disk_stop).map_err(anyhow::Error::msg)?;
    let dir = new
        .dir
        .map(|dir| {
            dir.canonicalize()
                .with_context(|| format!("no directory {}", dir.display()))
        })
        .transpose()?
        .map(|dir| dir.to_string_lossy().into_owned())
        .unwrap_or_default();
    let at = new.at.map_or(Ok(now()), |text| moment(text, now()))?;
    let booking = Booking {
        id: format!("k-{}", crate::lanes::new_id()),
        label: new.label.trim().chars().take(120).collect(),
        lanes: new.lanes.to_vec(),
        dir,
        at,
        after: new.after.map(str::to_owned),
        minutes: new.minutes,
        used: None,
        ended: None,
        disk_free: new.disk_free,
        disk_stop: new.disk_stop,
    };
    let id = booking.id.clone();
    change(&path(), move |bookings| {
        if let Some(after) = &booking.after
            && !bookings.iter().any(|b| b.id == *after)
        {
            bail!("no booking `{after}` (`citrus lane status` lists them)");
        }
        bookings.push(booking);
        let shown = schedule(bookings, now());
        let new = shown.last().context("the booking was just added")?.clone();
        // Two tasks in one lane at one time: the second learns it now.
        if let Some(other) = shown.iter().find(|b| {
            b.booking.id != id
                && b.start < new.end
                && new.start < b.end
                && b.booking
                    .lanes
                    .iter()
                    .any(|l| new.booking.lanes.contains(l))
        }) {
            bail!(
                "{}–{} is taken: {} ({}); book `--after {}` or another time",
                clock(other.start),
                clock(other.end),
                other.booking.label,
                other.booking.id,
                other.booking.id
            );
        }
        Ok(new)
    })
}

fn find<'a>(bookings: &'a mut [Booking], id: &str) -> Result<&'a mut Booking> {
    bookings
        .iter_mut()
        .find(|b| b.id == id)
        .with_context(|| format!("no booking `{id}` (`citrus lane status` lists them)"))
}

/// The task is done or will not come: what follows starts at once.
pub fn cancel(id: &str) -> Result<()> {
    change(&path(), |bookings| {
        find(bookings, id)?.ended = Some(now());
        Ok(())
    })
}

/// Move a booking and every later one by `minutes`.
pub fn shift(id: &str, minutes: i32) -> Result<usize> {
    change(&path(), |bookings| shift_in(bookings, id, minutes, now()))
}

fn shift_in(bookings: &mut [Booking], id: &str, minutes: i32, at: f64) -> Result<usize> {
    let shown = schedule(bookings, at);
    let from = shown
        .iter()
        .find(|b| b.booking.id == id)
        .with_context(|| format!("no booking `{id}` (`citrus lane status` lists them)"))?
        .start;
    let mut moved = 0;
    for (booking, times) in bookings.iter_mut().zip(&shown) {
        if times.start >= from && at < times.end {
            // One that follows another moves with it.
            if booking.after.is_none() || booking.id == id {
                booking.at = times.start + f64::from(minutes) * 60.0;
            }
            moved += 1;
        }
    }
    Ok(moved)
}

fn local(at: f64) -> libc::tm {
    let seconds = at as libc::time_t;
    // SAFETY: `tm` is plain data and both pointers are valid for the call.
    unsafe {
        let mut parts: libc::tm = std::mem::zeroed();
        libc::localtime_r(&seconds, &mut parts);
        parts
    }
}

/// `HH:MM` on this machine's clock.
pub fn clock(at: f64) -> String {
    let parts = local(at);
    format!("{:02}:{:02}", parts.tm_hour, parts.tm_min)
}

/// `HH:MM`, with the day in front when `at` is a day or more from `now`.
pub fn day_clock(at: f64, now: f64) -> String {
    if (at - now).abs() < 86_400.0 {
        return clock(at);
    }
    let parts = local(at);
    format!("{:02}.{:02} {}", parts.tm_mday, parts.tm_mon + 1, clock(at))
}

/// `+MINUTES`, or the next `HH:MM` on this machine's clock.
pub fn moment(text: &str, at: f64) -> Result<f64> {
    let wrong = || format!("`{text}` is neither HH:MM nor +MINUTES");
    if let Some(minutes) = text.strip_prefix('+') {
        return Ok(at + f64::from(minutes.parse::<u16>().with_context(wrong)?) * 60.0);
    }
    let (hour, minute) = text.split_once(':').with_context(wrong)?;
    let (hour, minute): (i32, i32) = (
        hour.parse().with_context(wrong)?,
        minute.parse().with_context(wrong)?,
    );
    if !(0..24).contains(&hour) || !(0..60).contains(&minute) {
        bail!(wrong());
    }
    let mut parts = local(at);
    (parts.tm_hour, parts.tm_min, parts.tm_sec, parts.tm_isdst) = (hour, minute, 0, -1);
    // SAFETY: `parts` is a valid `tm`; mktime normalises it in place.
    let mut next = unsafe { libc::mktime(&mut parts) } as f64;
    // This very minute means now, not tomorrow.
    if next + 60.0 <= at {
        parts.tm_mday += 1;
        (parts.tm_hour, parts.tm_min, parts.tm_isdst) = (hour, minute, -1);
        // SAFETY: as above.
        next = unsafe { libc::mktime(&mut parts) } as f64;
    }
    Ok(next)
}

pub fn describe(shown: &Shown, at: f64) -> String {
    let disk = |what: &str, gib: Option<u64>| {
        gib.map_or_else(String::new, |gib| format!(" · {what} {gib} GiB free"))
    };
    format!(
        "booked {}–{} {} · {}{}{}{} · {}",
        clock(shown.start),
        clock(shown.end),
        shown.booking.lanes.join(","),
        shown.booking.label,
        if at < shown.start {
            ""
        } else if shown.booking.used.is_some() {
            " (in use)"
        } else {
            " (nobody came yet)"
        },
        disk("starts with", shown.booking.disk_free),
        disk("stops under", shown.booking.disk_stop),
        shown.booking.id
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn booking(id: &str, at: f64, after: Option<&str>) -> Booking {
        Booking {
            id: id.into(),
            label: format!("task {id}"),
            lanes: vec!["mac-sim".into()],
            dir: format!("/work/{id}"),
            at,
            after: after.map(str::to_owned),
            minutes: 30,
            used: None,
            ended: None,
            disk_free: None,
            disk_stop: None,
        }
    }

    fn why(list: &[Booking], cwd: &str, expected: f64, at: f64) -> Option<String> {
        blocked(&schedule(list, at), "mac-sim", None, cwd, expected, at)
    }

    #[test]
    fn a_bookings_disk_limits_are_its_own_commands_only() {
        let night = Booking {
            disk_free: Some(22),
            disk_stop: Some(15),
            ..booking("night", 1000.0, None)
        };
        let shown = schedule(&[booking("calls", 0.0, None), night], 500.0);
        let of =
            |lane: &str, id: Option<&str>, cwd: &str, at: f64| limits(&shown, lane, id, cwd, at);
        let both = Some((
            DiskLimits::new(Some(22), Some(15)).unwrap(),
            "night".to_owned(),
        ));
        // By id also before it opens: the command waits for the booking.
        assert_eq!(of("mac-sim", Some("night"), "/", 500.0), both);
        assert_eq!(of("mac-sim", None, "/work/night/app", 500.0), None);
        assert_eq!(of("mac-sim", None, "/work/night/app", 1100.0), both);
        for (lane, id, cwd, at) in [
            ("heavy", Some("night"), "/", 1100.0),
            ("mac-sim", None, "/work/other", 1100.0),
            ("mac-sim", Some("night"), "/", 9000.0),
            ("mac-sim", Some("calls"), "/", 500.0),
        ] {
            assert_eq!(of(lane, id, cwd, at), None, "{lane} {id:?} {cwd} {at}");
        }
        assert!(describe(&shown[1], 1100.0).contains("starts with 22 GiB free"));
    }

    /// 24.12 05:55: a benchmark took the Mac in the middle of planned work.
    #[test]
    fn others_wait_while_a_booking_is_open_and_its_own_commands_pass() {
        let list = [booking("a", 10_000.0, None)];
        assert!(
            why(&list, "/work/b", 0.0, 10_100.0)
                .unwrap()
                .starts_with(NOTE)
        );
        assert_eq!(why(&list, "/work/a/sub", 0.0, 10_100.0), None);
        let shown = schedule(&list, 10_100.0);
        assert_eq!(
            blocked(&shown, "mac-sim", Some("a"), "/", 0.0, 10_100.0),
            None
        );
        assert_eq!(blocked(&shown, "heavy", None, "/", 0.0, 10_100.0), None);
    }

    #[test]
    fn a_long_command_does_not_start_just_before_a_booking() {
        let list = [booking("a", 10_000.0, None)];
        assert!(why(&list, "/work/b", 600.0, 9_700.0).is_some());
        assert_eq!(why(&list, "/work/b", 60.0, 9_700.0), None);
        assert_eq!(why(&list, "/work/a", 600.0, 9_700.0), None);
    }

    /// 24.12 05:50–06:23: the Xcode lane was kept for a copy that never began.
    #[test]
    fn a_booking_nobody_used_lapses_and_the_next_one_moves_up() {
        let mut list = [booking("a", 10_000.0, None), booking("b", 0.0, Some("a"))];
        assert!(why(&list, "/x", 0.0, 10_599.0).unwrap().contains("task a"));
        let shown = schedule(&list, 10_600.0);
        assert_eq!((shown[0].end, shown[1].start), (10_600.0, 10_600.0));
        list[0].used = Some(10_010.0);
        assert_eq!(schedule(&list, 10_700.0)[1].start, 11_800.0);
        // Done early: the next one starts at once.
        list[0].ended = Some(10_700.0);
        assert_eq!(schedule(&list, 10_700.0)[1].start, 10_700.0);
    }

    #[test]
    fn a_shift_moves_everything_later_once() {
        let mut list = [
            booking("early", 5_000.0, None),
            booking("a", 10_000.0, None),
            booking("b", 0.0, Some("a")),
            booking("c", 20_000.0, None),
        ];
        assert_eq!(shift_in(&mut list, "a", 10, 4_000.0).unwrap(), 3);
        let starts: Vec<f64> = schedule(&list, 4_000.0).iter().map(|b| b.start).collect();
        assert_eq!(starts, [5_000.0, 10_600.0, 12_400.0, 20_600.0]);
        assert!(shift_in(&mut list, "none", 10, 4_000.0).is_err());
    }

    #[test]
    fn a_time_of_day_is_the_next_one() {
        let at = now();
        assert_eq!(moment("+15", at).unwrap(), at + 900.0);
        let next = moment(&clock(at + 7200.0), at).unwrap();
        assert!((next - at - 7200.0).abs() <= 60.0, "{next} {at}");
        let past = moment(&clock(at - 7200.0), at).unwrap();
        assert!((past - at - 79_200.0).abs() <= 3660.0, "{past} {at}");
        for wrong in ["", "7", "24:00", "07:60", "+x"] {
            assert!(moment(wrong, at).is_err(), "{wrong}");
        }
    }
}
