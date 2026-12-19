//! Node schedules: the weekly windows in which each node is open to the farm.
//!
//! The owner describes them in a YAML file (`FARM_SCHEDULE_FILE`, format in
//! the README): a time zone, how long before a window ends new leases stop
//! (`close_margin`), how long running leases continue after it ends
//! (`grace`), and per node a list of windows such as `tue-sat 08:00-16:00`.
//! A window whose end is not after its start runs past midnight into the next
//! day; `00:00`-`24:00` is a whole day.
//!
//! The file is checked strictly when the broker starts. Everything else here
//! is pure: [`Schedule::open_times`] turns a node's windows into the absolute
//! intervals around a given moment, so tests pick any moment they like.
//!
//! Local times that do not exist or occur twice (daylight saving changes)
//! are resolved the usual way (RFC 5545, Temporal's `compatible`): a time
//! skipped by a gap is moved forward by the gap's length, and a repeated time
//! means its first occurrence.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use jiff::civil::{Date, Time};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;

use crate::app::duration::parse_duration;

/// How far around a moment window instances are computed. A weekly schedule
/// repeats within 7 days and a window lasts at most a day, so 9 days on each
/// side always reach the previous close and the next opening, if any.
const HORIZON: SignedDuration = SignedDuration::from_hours(9 * 24);

/// A validated schedule file.
#[derive(Clone, Debug)]
pub(super) struct Schedule {
    timezone: TimeZone,
    /// New leases stop this long before a window ends.
    pub(crate) close_margin: Duration,
    /// Running leases continue this long after a window ends.
    pub(crate) grace: Duration,
    nodes: BTreeMap<String, Vec<Window>>,
}

/// One weekly window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Window {
    /// Days the window starts on, Monday first.
    days: [bool; 7],
    from: Time,
    /// `None` is 24:00, the end of the day.
    to: Option<Time>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSchedule {
    timezone: String,
    close_margin: String,
    grace: String,
    nodes: BTreeMap<String, RawNode>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawNode {
    windows: Vec<RawWindow>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawWindow {
    days: String,
    from: String,
    to: String,
}

const DAY_NAMES: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
const FULL_DAY_NAMES: [&str; 7] = [
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
];

fn parse_day(raw: &str) -> Result<usize, String> {
    let lower = raw.trim().to_ascii_lowercase();
    DAY_NAMES
        .iter()
        .position(|day| *day == lower)
        .or_else(|| FULL_DAY_NAMES.iter().position(|day| *day == lower))
        .ok_or_else(|| format!("unknown day {raw:?} (use mon, tue, wed, thu, fri, sat, sun)"))
}

/// Parses `mon-fri`, `sat,sun`, `mon,wed-fri` or `fri-mon` (wrapping past
/// Sunday).
fn parse_days(raw: &str) -> Result<[bool; 7], String> {
    let mut days = [false; 7];
    for item in raw.split(',') {
        let item = item.trim();
        if item.is_empty() {
            return Err(format!("days {raw:?} has an empty item"));
        }
        if let Some((first, last)) = item.split_once('-') {
            let (first, last) = (parse_day(first)?, parse_day(last)?);
            let mut day = first;
            loop {
                days[day] = true;
                if day == last {
                    break;
                }
                day = (day + 1) % 7;
            }
        } else {
            days[parse_day(item)?] = true;
        }
    }
    Ok(days)
}

/// Parses `H:MM`, `HH:MM` or `HH:MM:SS`. `24:00` (the end of the day) is
/// accepted only when `end_of_day` is allowed, and returned as `None`.
fn parse_time(raw: &str, allow_end_of_day: bool) -> Result<Option<Time>, String> {
    let invalid = || format!("time {raw:?} is not HH:MM or HH:MM:SS");
    let parts: Vec<&str> = raw.trim().split(':').collect();
    let number = |part: &str, max_len: usize| -> Result<i8, String> {
        if part.is_empty() || part.len() > max_len || !part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        part.parse().map_err(|_overflow| invalid())
    };
    let (hour, minute, second) = match parts.as_slice() {
        [h, m] if m.len() == 2 => (number(h, 2)?, number(m, 2)?, 0),
        [h, m, s] if m.len() == 2 && s.len() == 2 => (number(h, 2)?, number(m, 2)?, number(s, 2)?),
        _ => return Err(invalid()),
    };
    if hour == 24 && minute == 0 && second == 0 {
        return if allow_end_of_day {
            Ok(None)
        } else {
            Err(format!("a window cannot start at {raw:?}; use \"00:00\""))
        };
    }
    Time::new(hour, minute, second, 0)
        .map(Some)
        .map_err(|_range| invalid())
}

impl Window {
    fn parse(raw: &RawWindow) -> Result<Self, String> {
        let days = parse_days(&raw.days)?;
        let from = parse_time(&raw.from, false)?.unwrap_or(Time::midnight());
        let to = parse_time(&raw.to, true)?;
        if to == Some(from) {
            return Err(format!(
                "from and to are both {:?}; for a whole day write from: \"00:00\", to: \"24:00\"",
                raw.from
            ));
        }
        Ok(Self { days, from, to })
    }

    /// The window's instance starting on `date`, if it starts that day.
    fn instance(&self, date: Date, tz: &TimeZone) -> Option<(Timestamp, Timestamp)> {
        let weekday = usize::try_from(date.weekday().to_monday_zero_offset()).ok()?;
        if !self.days.get(weekday).copied().unwrap_or(false) {
            return None;
        }
        let at = |date: Date, time: Time| tz.to_timestamp(date.to_datetime(time)).ok();
        let start = at(date, self.from)?;
        let end = match self.to {
            None => at(date.tomorrow().ok()?, Time::midnight())?,
            Some(to) if to > self.from => at(date, to)?,
            Some(to) => at(date.tomorrow().ok()?, to)?,
        };
        // A daylight saving gap can swallow a short window entirely.
        (start < end).then_some((start, end))
    }
}

const DAY_SECS: i64 = 86_400;
const WEEK_SECS: i64 = 7 * DAY_SECS;

/// A node's openings over one week, in wall-clock seconds from Monday
/// 00:00, with touching and overlapping windows joined (also across the
/// end of the week). `None` when the node is open the whole week.
fn weekly_openings(windows: &[Window]) -> Option<Vec<(i64, i64)>> {
    let secs = |time: Time| {
        i64::from(time.hour()) * 3600 + i64::from(time.minute()) * 60 + i64::from(time.second())
    };
    let mut spans: Vec<(i64, i64)> = Vec::new();
    for window in windows {
        let from = secs(window.from);
        let length = match window.to {
            None => DAY_SECS - from,
            Some(to) if secs(to) > from => secs(to) - from,
            Some(to) => DAY_SECS - from + secs(to),
        };
        for (day, _) in window.days.iter().enumerate().filter(|(_, on)| **on) {
            let start = i64::try_from(day).unwrap_or(0) * DAY_SECS + from;
            spans.push((start, start + length));
        }
    }
    spans.sort_unstable();
    let mut joined: Vec<(i64, i64)> = Vec::new();
    for (start, end) in spans {
        match joined.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => joined.push((start, end)),
        }
    }
    // An opening that runs past Sunday midnight joins Monday's first one.
    if joined.len() > 1
        && let (Some(&first), Some(last)) = (joined.first(), joined.last())
        && last.1 >= first.0 + WEEK_SECS
    {
        let end = last.1.max(first.1 + WEEK_SECS);
        joined.remove(0);
        if let Some(last) = joined.last_mut() {
            last.1 = end;
        }
    }
    if joined.iter().any(|(start, end)| end - start >= WEEK_SECS) {
        return None;
    }
    Some(joined)
}

/// Rejects openings no longer than `close_margin`: such a node would be
/// `closing` all through them and never take a lease, while its next
/// opening time promised otherwise.
fn check_margin(name: &str, windows: &[Window], close_margin: Duration) -> Result<(), String> {
    let margin = i64::try_from(close_margin.as_secs()).unwrap_or(i64::MAX);
    if margin == 0 {
        return Ok(());
    }
    for (start, end) in weekly_openings(windows).into_iter().flatten() {
        if end - start <= margin {
            let at = start.rem_euclid(WEEK_SECS);
            let day = DAY_NAMES
                .get(usize::try_from(at / DAY_SECS).unwrap_or(0))
                .copied()
                .unwrap_or("mon");
            let clock = at % DAY_SECS;
            return Err(format!(
                "node {name}: the opening from {day} {:02}:{:02} lasts {}, not longer than \
                 close_margin ({}), so the node would never take a lease; lengthen the window \
                 or shorten close_margin",
                clock / 3600,
                clock % 3600 / 60,
                human(end - start),
                human(margin),
            ));
        }
    }
    Ok(())
}

/// Seconds as `1h 30m`, `45m` or `20s`.
fn human(secs: i64) -> String {
    let parts = [
        (secs / 3600, "h"),
        (secs % 3600 / 60, "m"),
        (secs % 60, "s"),
    ];
    let text: Vec<String> = parts
        .iter()
        .filter(|(value, _)| *value > 0)
        .map(|(value, unit)| format!("{value}{unit}"))
        .collect();
    if text.is_empty() {
        "0s".to_owned()
    } else {
        text.join(" ")
    }
}

/// A node name as Nomad reports it: short and printable.
pub(super) fn is_node_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.chars().all(|c| c.is_ascii_graphic())
}

impl Schedule {
    /// Reads and checks a schedule file.
    pub(crate) fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        Self::parse(&text).map_err(|error| format!("{}: {error}", path.display()))
    }

    /// Parses and checks a schedule from YAML text.
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let raw: RawSchedule = serde_norway::from_str(text).map_err(|error| error.to_string())?;
        let timezone = TimeZone::get(raw.timezone.trim())
            .map_err(|error| format!("timezone {:?}: {error}", raw.timezone))?;
        let close_margin =
            parse_duration(&raw.close_margin).map_err(|error| format!("close_margin: {error}"))?;
        let grace = parse_duration(&raw.grace).map_err(|error| format!("grace: {error}"))?;
        if raw.nodes.is_empty() {
            return Err(
                "nodes is empty: list every node, with windows: [] for one that never opens"
                    .to_owned(),
            );
        }
        let mut nodes = BTreeMap::new();
        for (name, node) in &raw.nodes {
            if !is_node_name(name) {
                return Err(format!("node name {name:?} is not a Nomad node name"));
            }
            let windows = node
                .windows
                .iter()
                .enumerate()
                .map(|(index, window)| {
                    Window::parse(window)
                        .map_err(|error| format!("node {name}, window {}: {error}", index + 1))
                })
                .collect::<Result<Vec<_>, _>>()?;
            check_margin(name, &windows, close_margin)?;
            nodes.insert(name.clone(), windows);
        }
        Ok(Self {
            timezone,
            close_margin,
            grace,
            nodes,
        })
    }

    /// The nodes the file lists.
    pub(crate) fn node_names(&self) -> impl Iterator<Item = &str> {
        self.nodes.keys().map(String::as_str)
    }

    /// When the node is open around `now`, or `None` if the file does not
    /// list it.
    pub(crate) fn open_times(&self, node: &str, now: Timestamp) -> Option<OpenTimes> {
        let windows = self.nodes.get(node)?;
        let mut times = OpenTimes::never(now);
        let tz = &self.timezone;
        let first = add_signed(now, -HORIZON)
            .to_zoned_datetime(tz.clone())
            .date();
        let last = add_signed(now, HORIZON)
            .to_zoned_datetime(tz.clone())
            .date();
        // Windows that started the day before `first` may reach into it.
        let mut date = first.yesterday().unwrap_or(first);
        while date <= last {
            for window in windows {
                if let Some((start, end)) = window.instance(date, tz) {
                    times.add(start, end);
                }
            }
            let Ok(next) = date.tomorrow() else { break };
            date = next;
        }
        Some(times)
    }
}

fn add_signed(at: Timestamp, duration: SignedDuration) -> Timestamp {
    at.checked_add(duration).unwrap_or_else(|_| {
        if duration.is_negative() {
            Timestamp::MIN
        } else {
            Timestamp::MAX
        }
    })
}

/// When a node is open, as disjoint, sorted, non-touching half-open
/// intervals within a horizon around one moment. An interval that reaches
/// the horizon's end has no known end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct OpenTimes {
    spans: Vec<(Timestamp, Timestamp)>,
    horizon_start: Timestamp,
    horizon_end: Timestamp,
}

impl OpenTimes {
    /// Never open.
    pub(crate) fn never(now: Timestamp) -> Self {
        Self {
            spans: Vec::new(),
            horizon_start: add_signed(now, -HORIZON),
            horizon_end: add_signed(now, HORIZON),
        }
    }

    /// Always open.
    pub(crate) fn always(now: Timestamp) -> Self {
        let mut times = Self::never(now);
        times.spans.push((times.horizon_start, times.horizon_end));
        times
    }

    fn add(&mut self, start: Timestamp, end: Timestamp) {
        let (start, end) = (start.max(self.horizon_start), end.min(self.horizon_end));
        if start < end {
            self.spans.push((start, end));
            self.normalize();
        }
    }

    fn normalize(&mut self) {
        self.spans.sort();
        let mut merged: Vec<(Timestamp, Timestamp)> = Vec::with_capacity(self.spans.len());
        for &(start, end) in &self.spans {
            match merged.last_mut() {
                Some(last) if start <= last.1 => last.1 = last.1.max(end),
                _ => merged.push((start, end)),
            }
        }
        self.spans = merged;
    }

    /// Forces the node open or closed from `from` until `until` (`None`:
    /// for good), the way a manual override does.
    pub(crate) fn set(&mut self, from: Timestamp, until: Option<Timestamp>, open: bool) {
        let until = until.map_or(self.horizon_end, |until| until.min(self.horizon_end));
        if from >= until {
            return;
        }
        let mut spans = Vec::with_capacity(self.spans.len() + 1);
        for &(start, end) in &self.spans {
            if start < from {
                spans.push((start, end.min(from)));
            }
            if end > until {
                spans.push((start.max(until), end));
            }
        }
        if open {
            spans.push((from, until));
        }
        self.spans = spans.into_iter().filter(|(s, e)| s < e).collect();
        self.normalize();
    }

    fn span_at(&self, at: Timestamp) -> Option<(Timestamp, Timestamp)> {
        self.spans
            .iter()
            .copied()
            .find(|&(start, end)| start <= at && at < end)
    }

    /// Whether the node is open at `at`.
    pub(crate) fn is_open(&self, at: Timestamp) -> bool {
        self.span_at(at).is_some()
    }

    /// When the opening that covers `at` ends; `None` when it is closed at
    /// `at` or no end is in sight.
    pub(crate) fn closes_after(&self, at: Timestamp) -> Option<Timestamp> {
        self.span_at(at)
            .map(|(_, end)| end)
            .filter(|end| *end < self.horizon_end)
    }

    /// The first opening that starts after `at`.
    pub(crate) fn opens_after(&self, at: Timestamp) -> Option<Timestamp> {
        self.spans
            .iter()
            .map(|&(start, _)| start)
            .find(|start| *start > at)
    }

    /// When the last opening that ended at or before `at` ended.
    pub(crate) fn closed_since(&self, at: Timestamp) -> Option<Timestamp> {
        self.spans
            .iter()
            .rev()
            .map(|&(_, end)| end)
            .find(|end| *end <= at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = r#"
timezone: Europe/Berlin
close_margin: 15m
grace: 10m
nodes:
  node-a:
    windows:
      - { days: mon-sun, from: "00:00", to: "24:00" }
  node-b:
    windows:
      - { days: mon-fri, from: "19:45", to: "06:15" }
      - { days: "sat,sun", from: "00:00", to: "24:00" }
  node-c:
    windows:
      - { days: mon-fri, from: "12:15", to: "15:45" }
  node-d:
    windows: []
"#;

    fn schedule() -> Schedule {
        Schedule::parse(EXAMPLE).unwrap()
    }

    /// A moment given as Berlin wall time.
    fn berlin(raw: &str) -> Timestamp {
        TimeZone::get("Europe/Berlin")
            .unwrap()
            .to_timestamp(raw.parse().unwrap())
            .unwrap()
    }

    #[test]
    fn the_repository_example_is_valid() {
        let schedule = Schedule::parse(include_str!("../../../../schedule.example.yaml")).unwrap();
        assert_eq!(schedule.node_names().count(), 4);
        // Tuesday 2026-01-06, 23:00 in Berlin: node-b's night window.
        let night = berlin("2026-01-06T23:00");
        let times = schedule.open_times("node-b", night).unwrap();
        assert_eq!(times.closes_after(night), Some(berlin("2026-01-07T07:30")));
    }

    #[test]
    fn reads_the_example() {
        let schedule = schedule();
        assert_eq!(schedule.close_margin, Duration::from_mins(15));
        assert_eq!(schedule.grace, Duration::from_mins(10));
        assert_eq!(
            schedule.node_names().collect::<Vec<_>>(),
            ["node-a", "node-b", "node-c", "node-d"]
        );
        assert!(schedule.open_times("node-x", Timestamp::now()).is_none());
    }

    #[test]
    fn round_the_clock_has_no_end() {
        // 2026-01-07 is a Wednesday.
        let now = berlin("2026-01-07T03:00");
        let times = schedule().open_times("node-a", now).unwrap();
        assert!(times.is_open(now));
        assert_eq!(times.closes_after(now), None);
        assert_eq!(times.closed_since(now), None);
    }

    #[test]
    fn window_through_midnight() {
        let schedule = schedule();
        let now = berlin("2026-01-07T23:00");
        let times = schedule.open_times("node-b", now).unwrap();
        assert!(times.is_open(now));
        assert_eq!(times.closes_after(now), Some(berlin("2026-01-08T06:15")));

        let after = berlin("2026-01-08T06:15");
        let times = schedule.open_times("node-b", after).unwrap();
        assert!(!times.is_open(after), "the end is exclusive");
        assert_eq!(times.closed_since(after), Some(after));
        assert_eq!(times.opens_after(after), Some(berlin("2026-01-08T19:45")));
    }

    #[test]
    fn friday_night_runs_into_the_weekend() {
        // Friday 19:45 to Saturday 06:15 joins the whole weekend, which
        // joins Monday 19:45 only after a gap on Monday.
        let now = berlin("2026-01-09T23:30");
        let times = schedule().open_times("node-b", now).unwrap();
        assert_eq!(times.closes_after(now), Some(berlin("2026-01-12T00:00")));
        // Sunday's window ends at 24:00; Monday's night window starts at 19:45.
        let monday = berlin("2026-01-12T12:00");
        let times = schedule().open_times("node-b", monday).unwrap();
        assert!(!times.is_open(monday));
        assert_eq!(times.opens_after(monday), Some(berlin("2026-01-12T19:45")));
        assert_eq!(times.closed_since(monday), Some(berlin("2026-01-12T00:00")));
    }

    #[test]
    fn day_ranges_and_lists() {
        assert_eq!(
            parse_days("mon-fri").unwrap(),
            [true, true, true, true, true, false, false]
        );
        assert_eq!(
            parse_days("fri-mon").unwrap(),
            [true, false, false, false, true, true, true]
        );
        assert_eq!(
            parse_days("Mon, wed-thu ,sunday").unwrap(),
            [true, false, true, true, false, false, true]
        );
        assert!(parse_days("tue-tue").unwrap()[1]);
        parse_days("mon-").unwrap_err();
        parse_days("mon,,tue").unwrap_err();
        parse_days("weekdays").unwrap_err();
    }

    #[test]
    fn weekend_closes_a_weekday_window() {
        let saturday = berlin("2026-01-10T12:00");
        let times = schedule().open_times("node-c", saturday).unwrap();
        assert!(!times.is_open(saturday));
        assert_eq!(
            times.opens_after(saturday),
            Some(berlin("2026-01-12T12:15"))
        );
        assert_eq!(
            times.closed_since(saturday),
            Some(berlin("2026-01-09T15:45"))
        );
    }

    #[test]
    fn empty_windows_never_open() {
        let now = berlin("2026-01-07T12:00");
        let times = schedule().open_times("node-d", now).unwrap();
        assert!(!times.is_open(now));
        assert_eq!(times.opens_after(now), None);
        assert_eq!(times.closed_since(now), None);
    }

    #[test]
    fn times_parse_strictly() {
        assert_eq!(
            parse_time("9:05", false).unwrap(),
            Some(Time::constant(9, 5, 0, 0))
        );
        assert_eq!(
            parse_time("23:59:30", false).unwrap(),
            Some(Time::constant(23, 59, 30, 0))
        );
        assert_eq!(parse_time("24:00", true).unwrap(), None);
        parse_time("24:00", false).unwrap_err();
        for bad in [
            "24:01", "12", "12:5", "1:00 pm", "-1:00", "12:60", "123:00", "",
        ] {
            parse_time(bad, true).expect_err(bad);
        }
    }

    #[test]
    fn rejects_bad_files_with_a_pointer() {
        let cases = [
            (
                "timezone: Mars/Base\nclose_margin: 1m\ngrace: 1m\nnodes: {a: {windows: []}}",
                "timezone",
            ),
            (
                "timezone: UTC\nclose_margin: soon\ngrace: 1m\nnodes: {a: {windows: []}}",
                "close_margin",
            ),
            (
                "timezone: UTC\nclose_margin: 1m\ngrace: -1m\nnodes: {a: {windows: []}}",
                "grace",
            ),
            (
                "timezone: UTC\nclose_margin: 1m\ngrace: 1m\nnodes: {}",
                "nodes is empty",
            ),
            (
                "timezone: UTC\nclose_margin: 1m\ngrace: 1m\nnodes: {a: {windows: [{days: mon, from: '10:00', to: '10:00'}]}}",
                "node a, window 1",
            ),
            (
                "timezone: UTC\nclose_margin: 1m\ngrace: 1m\nnodes: {a: {windows: [{days: moon, from: '10:00', to: '11:00'}]}}",
                "moon",
            ),
            (
                "timezone: UTC\nclose_margin: 1m\ngrace: 1m\nnodes: {a: {windows: [{days: mon, form: '10:00', to: '11:00'}]}}",
                "form",
            ),
            (
                "timezone: UTC\nclose_margin: 1m\nnodes: {a: {windows: []}}",
                "grace",
            ),
            (
                "timezone: UTC\nclose_margin: 1m\ngrace: 1m\nextra: 1\nnodes: {a: {windows: []}}",
                "extra",
            ),
            (
                "timezone: UTC\nclose_margin: 1m\ngrace: 1m\nnodes: {'two words': {windows: []}}",
                "two words",
            ),
        ];
        for (text, needle) in cases {
            let error = Schedule::parse(text).unwrap_err();
            assert!(error.contains(needle), "{needle}: {error}");
        }
    }

    #[test]
    fn unquoted_times_are_read() {
        let schedule = Schedule::parse(
            "timezone: UTC\nclose_margin: 0s\ngrace: 0s\nnodes:\n  a:\n    windows:\n      - days: mon-sun\n        from: 08:00\n        to: 20:00\n",
        )
        .unwrap();
        let noon: Timestamp = "2026-01-07T12:00:00Z".parse().unwrap();
        assert!(schedule.open_times("a", noon).unwrap().is_open(noon));
    }

    #[test]
    fn spring_forward_gap() {
        // Berlin skips 02:00-03:00 on 2026-03-29 (a Sunday). A window from
        // 02:30 starts at 03:30 local, moved forward by the gap; one ending at
        // 02:30 ends at 03:30 too.
        let text = "timezone: Europe/Berlin\nclose_margin: 0s\ngrace: 0s\nnodes:\n  a:\n    windows:\n      - { days: sun, from: \"02:30\", to: \"06:00\" }\n  b:\n    windows:\n      - { days: sat, from: \"21:15\", to: \"02:30\" }\n";
        let schedule = Schedule::parse(text).unwrap();
        let start: Timestamp = "2026-03-29T01:30:00Z".parse().unwrap(); // 03:30 CEST
        let times = schedule.open_times("a", start).unwrap();
        assert!(times.is_open(start));
        assert!(!times.is_open("2026-03-29T01:29:59Z".parse().unwrap()));

        let night = berlin("2026-03-28T23:00");
        let times = schedule.open_times("b", night).unwrap();
        assert_eq!(times.closes_after(night), Some(start));
        // 21:15 CET to 03:30 CEST is 5 h 15 min, not 6 h 15 min.
        assert_eq!(
            times
                .closes_after(night)
                .unwrap()
                .duration_since(berlin("2026-03-28T21:15")),
            SignedDuration::from_mins(315)
        );
    }

    #[test]
    fn fall_back_repeats_an_hour() {
        // Berlin repeats 02:00-03:00 on 2026-10-25 (a Sunday). A window
        // ending at 02:30 ends at the first 02:30 (CEST); one starting at 02:30
        // starts then too.
        let text = "timezone: Europe/Berlin\nclose_margin: 0s\ngrace: 0s\nnodes:\n  a:\n    windows:\n      - { days: sat, from: \"21:15\", to: \"02:30\" }\n  b:\n    windows:\n      - { days: sun, from: \"02:30\", to: \"04:00\" }\n";
        let schedule = Schedule::parse(text).unwrap();
        let first_0230: Timestamp = "2026-10-25T00:30:00Z".parse().unwrap(); // 02:30 CEST
        let night: Timestamp = "2026-10-24T21:00:00Z".parse().unwrap(); // 23:00 CEST
        let times = schedule.open_times("a", night).unwrap();
        assert_eq!(times.closes_after(night), Some(first_0230));

        let times = schedule.open_times("b", first_0230).unwrap();
        assert!(times.is_open(first_0230));
        // 02:30 CEST to 04:00 CET is two and a half hours.
        assert_eq!(
            times.closes_after(first_0230),
            Some("2026-10-25T03:00:00Z".parse().unwrap())
        );
    }

    #[test]
    fn whole_days_follow_daylight_saving() {
        // A whole Sunday on the spring change lasts 23 hours.
        let text = "timezone: Europe/Berlin\nclose_margin: 0s\ngrace: 0s\nnodes:\n  a:\n    windows:\n      - { days: sun, from: \"00:00\", to: \"24:00\" }\n";
        let schedule = Schedule::parse(text).unwrap();
        let noon = berlin("2026-03-29T12:00");
        let times = schedule.open_times("a", noon).unwrap();
        let start = berlin("2026-03-29T00:00");
        let end = times.closes_after(noon).unwrap();
        assert_eq!(end, berlin("2026-03-30T00:00"));
        assert_eq!(end.duration_since(start), SignedDuration::from_hours(23));
    }

    #[test]
    fn overrides_cut_and_extend_openings() {
        let now = berlin("2026-01-07T13:00");
        let mut times = schedule().open_times("node-c", now).unwrap();
        // Closed for an hour from now, then the window continues.
        times.set(now, Some(berlin("2026-01-07T14:00")), false);
        assert!(!times.is_open(now));
        assert_eq!(times.opens_after(now), Some(berlin("2026-01-07T14:00")));
        assert_eq!(times.closed_since(now), Some(now));

        // Opened until late evening: one opening from now to 21:30.
        let mut times = schedule().open_times("node-c", now).unwrap();
        times.set(now, Some(berlin("2026-01-07T21:30")), true);
        assert_eq!(times.closes_after(now), Some(berlin("2026-01-07T21:30")));

        // Closed for good.
        let mut times = schedule().open_times("node-c", now).unwrap();
        times.set(now, None, false);
        assert_eq!(times.opens_after(now), None);
    }

    #[test]
    fn always_and_never() {
        let now = Timestamp::now();
        assert!(OpenTimes::always(now).is_open(now));
        assert_eq!(OpenTimes::always(now).closes_after(now), None);
        assert!(!OpenTimes::never(now).is_open(now));
        assert_eq!(OpenTimes::never(now).opens_after(now), None);
    }

    fn with_margin(margin: &str, windows: &str) -> Result<Schedule, String> {
        Schedule::parse(&format!(
            "timezone: UTC\nclose_margin: {margin}\ngrace: 0s\nnodes:\n  a:\n    windows:\n{windows}"
        ))
    }

    #[test]
    fn openings_must_outlast_the_close_margin() {
        let error = with_margin(
            "30m",
            "      - { days: mon, from: \"10:00\", to: \"10:30\" }\n",
        )
        .unwrap_err();
        assert!(
            error.contains("node a") && error.contains("mon 10:00") && error.contains("30m"),
            "{error}"
        );
        with_margin(
            "30m",
            "      - { days: mon, from: \"10:00\", to: \"10:31\" }\n",
        )
        .unwrap();

        // Joined windows count as one opening, also through midnight and
        // across the end of the week.
        with_margin(
            "30m",
            "      - { days: mon, from: \"23:45\", to: \"24:00\" }\n      - { days: tue, from: \"00:00\", to: \"00:20\" }\n",
        )
        .unwrap();
        let error = with_margin(
            "30m",
            "      - { days: sun, from: \"23:50\", to: \"24:00\" }\n      - { days: mon, from: \"00:00\", to: \"00:15\" }\n",
        )
        .unwrap_err();
        assert!(
            error.contains("sun 23:50") && error.contains("25m"),
            "{error}"
        );
        with_margin(
            "30m",
            "      - { days: sun, from: \"23:50\", to: \"00:30\" }\n",
        )
        .unwrap();

        // Round the clock and never are fine with any margin; so is no margin.
        with_margin(
            "6h",
            "      - { days: mon-sun, from: \"00:00\", to: \"24:00\" }\n",
        )
        .unwrap();
        Schedule::parse(
            "timezone: UTC\nclose_margin: 6h\ngrace: 0s\nnodes:\n  a:\n    windows: []\n",
        )
        .unwrap();
        with_margin(
            "0s",
            "      - { days: mon, from: \"10:00\", to: \"10:01\" }\n",
        )
        .unwrap();
    }
}
