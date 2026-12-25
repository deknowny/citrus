//! Civil time in a time zone without a time zone library: a POSIX TZ rule
//! (`CET-1CEST,M3.5.0,M10.5.0/3`), given as is or read from the footer of a
//! zoneinfo file (`Europe/Madrid`). The footer describes the zone's current
//! rule, which is all a weekly reset needs.

use crate::error::{Context as _, Result, bail, ensure};

/// Days since 1970-01-01 of a proleptic Gregorian date.
pub fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let month = i64::from(month);
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The date of a day number.
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// 0 = Monday … 6 = Sunday.
pub fn weekday(days: i64) -> u32 {
    // 1970-01-01 was a Thursday.
    (days + 3).rem_euclid(7) as u32
}

fn days_in_month(year: i64, month: u32) -> u32 {
    let next = if month == 12 {
        days_from_civil(year + 1, 1, 1)
    } else {
        days_from_civil(year, month + 1, 1)
    };
    (next - days_from_civil(year, month, 1)) as u32
}

/// `Mm.w.d/time`: day `d` (0 = Sunday) of week `w` (5 = the last) of month
/// `m`, at `time` seconds of local time.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Rule {
    month: u32,
    week: u32,
    day: u32,
    time: i64,
}

impl Rule {
    /// The day number it falls on in `year`.
    fn day_in(&self, year: i64) -> i64 {
        let first = days_from_civil(year, self.month, 1);
        // POSIX counts days from Sunday; `weekday` from Monday.
        let first_sunday_based = (weekday(first) + 1) % 7;
        let mut day = first + i64::from((self.day + 7 - first_sunday_based) % 7);
        day += i64::from(self.week - 1) * 7;
        let last = first + i64::from(days_in_month(year, self.month)) - 1;
        while day > last {
            day -= 7;
        }
        day
    }
}

/// A zone: a fixed offset, or standard and daylight time with the rules
/// switching between them. Offsets are seconds east of UTC.
#[derive(Debug, Clone, PartialEq)]
pub enum Zone {
    Fixed(i64),
    Rules {
        std: i64,
        dst: i64,
        start: RuleRef,
        end: RuleRef,
    },
}

/// A rule kept in a zone (public only so that `Zone` can name it).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RuleRef(Rule);

impl Zone {
    /// `UTC`, a POSIX TZ rule, or a zoneinfo name (`Europe/Madrid`, read
    /// under TZDIR or /usr/share/zoneinfo).
    pub fn named(name: &str) -> Result<Zone> {
        let name = name.trim();
        if matches!(name, "UTC" | "Etc/UTC" | "Z" | "") {
            return Ok(Zone::Fixed(0));
        }
        if name.contains(',')
            || (name.contains(|c: char| c.is_ascii_digit()) && !name.contains('/'))
        {
            return Zone::posix(name);
        }
        let dir = std::env::var("TZDIR").unwrap_or_else(|_| "/usr/share/zoneinfo".into());
        ensure!(
            !name.contains("..") && !name.starts_with('/'),
            "a zone name is like Europe/Madrid: {name}"
        );
        let path = std::path::Path::new(&dir).join(name);
        let bytes =
            std::fs::read(&path).with_context(|| format!("zone {name}: {}", path.display()))?;
        Zone::posix(
            &footer(&bytes).with_context(|| format!("zone {name}: no POSIX rule in its file"))?,
        )
    }

    /// This machine's zone: `TZ` when it names one, else the rule at the
    /// end of /etc/localtime, else UTC.
    pub fn here() -> Zone {
        if let Ok(name) = std::env::var("TZ")
            && let Ok(zone) = Zone::named(name.trim_start_matches(':'))
        {
            return zone;
        }
        std::fs::read("/etc/localtime")
            .ok()
            .and_then(|bytes| footer(&bytes))
            .and_then(|rule| Zone::posix(&rule).ok())
            .unwrap_or(Zone::Fixed(0))
    }

    /// A POSIX TZ string.
    pub fn posix(text: &str) -> Result<Zone> {
        let mut cursor = Cursor { text, at: 0 };
        cursor.name()?;
        let std = -cursor.offset()?;
        if cursor.done() {
            return Ok(Zone::Fixed(std));
        }
        cursor.name()?;
        let dst = if cursor.peek().is_some_and(|c| c != ',') {
            -cursor.offset()?
        } else {
            std + 3600
        };
        ensure!(
            cursor.eat(','),
            "a daylight-saving zone needs its rules: {text}"
        );
        let start = cursor.rule()?;
        ensure!(
            cursor.eat(','),
            "a daylight-saving zone needs an end rule: {text}"
        );
        let end = cursor.rule()?;
        ensure!(cursor.done(), "unexpected text in the zone rule: {text}");
        Ok(Zone::Rules {
            std,
            dst,
            start: RuleRef(start),
            end: RuleRef(end),
        })
    }

    /// The offset (seconds east of UTC) in force at `utc`.
    pub fn offset_at(&self, utc: i64) -> i64 {
        match self {
            Zone::Fixed(offset) => *offset,
            Zone::Rules {
                std,
                dst,
                start,
                end,
            } => {
                let (year, _, _) = civil_from_days((utc + std).div_euclid(86400));
                let transition = |rule: &Rule, year: i64, before: i64| {
                    rule.day_in(year) * 86400 + rule.time - before
                };
                let on = transition(&start.0, year, *std);
                let off = transition(&end.0, year, *dst);
                let daylight = if on < off {
                    utc >= on && utc < off
                } else {
                    // Southern hemisphere: daylight time spans the new year.
                    !(utc >= off && utc < on)
                };
                if daylight { *dst } else { *std }
            }
        }
    }

    /// The UTC instant of a local time; in a gap (clocks moved forward) the
    /// time after it, in a repeated hour the first one.
    pub fn to_utc(&self, local: i64) -> i64 {
        let offsets = match self {
            Zone::Fixed(offset) => return local - offset,
            Zone::Rules { std, dst, .. } => [*std, *dst],
        };
        let mut found: Vec<i64> = offsets
            .iter()
            .map(|offset| local - offset)
            .filter(|utc| self.offset_at(*utc) == local - utc)
            .collect();
        found.sort_unstable();
        match found.first() {
            Some(utc) => *utc,
            // A gap: the standard-time reading lands after the jump.
            None => local - offsets.iter().min().copied().unwrap_or(0),
        }
    }

    /// Local seconds since the epoch at `utc`.
    pub fn local(&self, utc: i64) -> i64 {
        utc + self.offset_at(utc)
    }
}

/// The POSIX rule ending a TZif (v2+) file: its last non-empty line.
fn footer(bytes: &[u8]) -> Option<String> {
    let text = bytes
        .rsplit(|b| *b == b'\n')
        .find(|line| !line.is_empty())?;
    let text = std::str::from_utf8(text).ok()?;
    (text.is_ascii() && !text.contains('\0')).then(|| text.to_owned())
}

struct Cursor<'a> {
    text: &'a str,
    at: usize,
}

impl Cursor<'_> {
    fn peek(&self) -> Option<char> {
        self.text[self.at..].chars().next()
    }
    fn done(&self) -> bool {
        self.at >= self.text.len()
    }
    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(c) {
            self.at += c.len_utf8();
            true
        } else {
            false
        }
    }
    /// `CET` or `<+03>`.
    fn name(&mut self) -> Result<()> {
        if self.eat('<') {
            let end = self.text[self.at..]
                .find('>')
                .context("an unclosed <zone name>")?;
            self.at += end + 1;
            return Ok(());
        }
        let start = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_alphabetic()) {
            self.at += 1;
        }
        ensure!(self.at - start >= 3, "a zone abbreviation in {}", self.text);
        Ok(())
    }
    fn number(&mut self) -> Result<i64> {
        let start = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.at += 1;
        }
        ensure!(self.at > start, "a number expected in {}", self.text);
        Ok(self.text[start..self.at].parse()?)
    }
    /// `[+-]hh[:mm[:ss]]` in seconds.
    fn offset(&mut self) -> Result<i64> {
        let sign = if self.eat('-') {
            -1
        } else {
            self.eat('+');
            1
        };
        let mut seconds = self.number()? * 3600;
        if self.eat(':') {
            seconds += self.number()? * 60;
            if self.eat(':') {
                seconds += self.number()?;
            }
        }
        Ok(sign * seconds)
    }
    /// `Mm.w.d[/time]`.
    fn rule(&mut self) -> Result<Rule> {
        if !self.eat('M') {
            bail!("only Mm.w.d zone rules are read: {}", self.text);
        }
        let month = self.number()? as u32;
        ensure!(self.eat('.'), "Mm.w.d in {}", self.text);
        let week = self.number()? as u32;
        ensure!(self.eat('.'), "Mm.w.d in {}", self.text);
        let day = self.number()? as u32;
        ensure!(
            (1..=12).contains(&month) && (1..=5).contains(&week) && day <= 6,
            "a rule out of range in {}",
            self.text
        );
        let time = if self.eat('/') { self.offset()? } else { 7200 };
        Ok(Rule {
            month,
            week,
            day,
            time,
        })
    }
}

/// `mon`…`sun` (or full names) as 0 = Monday … 6 = Sunday.
pub fn parse_weekday(text: &str) -> Result<u32> {
    let text = text.trim().to_ascii_lowercase();
    let names = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
    names
        .iter()
        .position(|name| text.starts_with(name))
        .map(|at| at as u32)
        .with_context(|| format!("a weekday is mon…sun: {text}"))
}

/// `17:00` in seconds after midnight.
pub fn parse_clock(text: &str) -> Result<i64> {
    let (hours, minutes) = text
        .trim()
        .split_once(':')
        .with_context(|| format!("a time is HH:MM: {text}"))?;
    let hours: i64 = hours.parse()?;
    let minutes: i64 = minutes.parse()?;
    ensure!(
        (0..24).contains(&hours) && (0..60).contains(&minutes),
        "a time is HH:MM: {text}"
    );
    Ok(hours * 3600 + minutes * 60)
}

/// The first `weekday` at `clock` local time strictly after `utc`.
pub fn next_weekly(zone: &Zone, weekday_wanted: u32, clock: i64, utc: i64) -> i64 {
    let today = zone.local(utc).div_euclid(86400);
    for ahead in 0..15 {
        let day = today + ahead;
        if weekday(day) != weekday_wanted {
            continue;
        }
        let at = zone.to_utc(day * 86400 + clock);
        if at > utc {
            return at;
        }
    }
    utc + 7 * 86400
}

/// `Tue 01.12 17:00` in the zone.
pub fn describe(zone: &Zone, utc: i64) -> String {
    let local = zone.local(utc);
    let days = local.div_euclid(86400);
    let (_, month, day) = civil_from_days(days);
    let seconds = local.rem_euclid(86400);
    let names = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    format!(
        "{} {day:02}.{month:02} {:02}:{:02}",
        names[weekday(days) as usize],
        seconds / 3600,
        seconds % 3600 / 60
    )
}

/// The local hour (0–23) at `utc`.
pub fn local_hour(zone: &Zone, utc: i64) -> u32 {
    (zone.local(utc).rem_euclid(86400) / 3600) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    const MADRID: &str = "CET-1CEST,M3.5.0,M10.5.0/3";

    fn utc(year: i64, month: u32, day: u32, hour: i64, minute: i64) -> i64 {
        days_from_civil(year, month, day) * 86400 + hour * 3600 + minute * 60
    }

    #[test]
    fn civil_days_round_trip() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(weekday(0), 3); // Thursday
        for days in [-1000, 0, 59, 10957, 20424, 30000] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
        assert_eq!(civil_from_days(days_from_civil(2026, 12, 1)), (2026, 12, 1));
        assert_eq!(weekday(days_from_civil(2026, 12, 1)), 1); // Tuesday
    }

    #[test]
    fn madrid_switches_on_the_last_sundays() {
        let zone = Zone::posix(MADRID).unwrap();
        // 2026: daylight time from Sun 29.03 01:00 UTC to Sun 25.10 01:00 UTC.
        assert_eq!(zone.offset_at(utc(2026, 3, 29, 0, 59)), 3600);
        assert_eq!(zone.offset_at(utc(2026, 3, 29, 1, 0)), 7200);
        assert_eq!(zone.offset_at(utc(2026, 10, 25, 0, 59)), 7200);
        assert_eq!(zone.offset_at(utc(2026, 10, 25, 1, 0)), 3600);
        assert_eq!(zone.offset_at(utc(2026, 11, 28, 12, 0)), 3600);
        assert_eq!(zone.offset_at(utc(2026, 7, 1, 12, 0)), 7200);
    }

    #[test]
    fn local_times_in_gaps_and_repeats() {
        let zone = Zone::posix(MADRID).unwrap();
        // 02:30 on 29.03.2026 does not exist: the time after the jump.
        let gap = days_from_civil(2026, 3, 29) * 86400 + 2 * 3600 + 1800;
        assert_eq!(zone.to_utc(gap), utc(2026, 3, 29, 1, 30));
        // 02:30 on 25.10.2026 happens twice: the first one (daylight time).
        let repeat = days_from_civil(2026, 10, 25) * 86400 + 2 * 3600 + 1800;
        assert_eq!(zone.to_utc(repeat), utc(2026, 10, 25, 0, 30));
    }

    #[test]
    fn weekly_resets_follow_daylight_time() {
        let zone = Zone::posix(MADRID).unwrap();
        let tue = parse_weekday("tue").unwrap();
        let sun = parse_weekday("Sunday").unwrap();
        let five = parse_clock("17:00").unwrap();
        let seven = parse_clock("07:00").unwrap();
        // Winter: 17:00 Madrid is 16:00 UTC.
        let now = utc(2026, 11, 28, 18, 0);
        assert_eq!(next_weekly(&zone, tue, five, now), utc(2026, 12, 1, 16, 0));
        assert_eq!(next_weekly(&zone, sun, seven, now), utc(2026, 11, 29, 6, 0));
        // Summer: 15:00 UTC.
        assert_eq!(
            next_weekly(&zone, tue, five, utc(2026, 7, 1, 0, 0)),
            utc(2026, 7, 7, 15, 0)
        );
        // On the reset itself the next one is a week later; a second before, it is now.
        let reset = utc(2026, 12, 1, 16, 0);
        assert_eq!(next_weekly(&zone, tue, five, reset - 1), reset);
        assert_eq!(next_weekly(&zone, tue, five, reset), reset + 7 * 86400);
        // The Sunday the clocks go back: 07:00 local is after the switch (UTC+1).
        assert_eq!(
            next_weekly(&zone, sun, seven, utc(2026, 10, 24, 12, 0)),
            utc(2026, 10, 25, 6, 0)
        );
        // The Sunday they go forward: 07:00 local is UTC+2.
        assert_eq!(
            next_weekly(&zone, sun, seven, utc(2026, 3, 28, 12, 0)),
            utc(2026, 3, 29, 5, 0)
        );
        assert_eq!(describe(&zone, reset), "Tue 01.12 17:00");
        assert_eq!(local_hour(&zone, reset), 17);
    }

    #[test]
    fn rules_parse_their_forms() {
        assert_eq!(Zone::posix("UTC0").unwrap(), Zone::Fixed(0));
        assert_eq!(Zone::posix("<+03>-3").unwrap(), Zone::Fixed(3 * 3600));
        assert!(Zone::posix("CET-1CEST,J60,J300").is_err());
        let southern = Zone::posix("AEST-10AEDT,M10.1.0,M4.1.0/3").unwrap();
        assert_eq!(southern.offset_at(utc(2026, 1, 15, 0, 0)), 11 * 3600);
        assert_eq!(southern.offset_at(utc(2026, 7, 15, 0, 0)), 10 * 3600);
        assert_eq!(
            footer(b"TZif2...\n\nCET-1CEST,M3.5.0,M10.5.0/3\n").unwrap(),
            MADRID
        );
        if std::path::Path::new("/usr/share/zoneinfo/Europe/Madrid").exists() {
            assert_eq!(
                Zone::named("Europe/Madrid").unwrap(),
                Zone::posix(MADRID).unwrap()
            );
        }
    }
}
