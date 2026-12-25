//! Which times can be booked. No I/O: the rules, the calendar and the clock come in,
//! start times go out, so the page, the check at booking time and the tests agree.

use chrono::{Datelike, Days, LocalResult, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Minutes from midnight, `[from, to)`. 1440 is the end of the day.
pub type Span = (u32, u32);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Schedule {
    pub id: String,
    pub name: String,
    pub tz: String,
    /// Sunday first.
    pub weekly: [Vec<Span>; 7],
    /// A date's own hours, instead of its weekday's. Empty means the day is off.
    pub dates: BTreeMap<NaiveDate, Vec<Span>>,
    pub default: bool,
}

impl Default for Schedule {
    fn default() -> Self {
        let day = vec![(540, 1020)];
        Schedule {
            id: String::new(), name: "Working hours".into(), tz: "UTC".into(),
            weekly: [vec![], day.clone(), day.clone(), day.clone(), day.clone(), day, vec![]],
            dates: BTreeMap::new(), default: false,
        }
    }
}

impl Schedule {
    /// What is wrong with it, as a sentence, or nothing.
    pub fn problem(&self) -> Option<String> {
        if self.tz.parse::<Tz>().is_err() {
            return Some(format!("{} is not a time zone amux knows.", self.tz));
        }
        for spans in self.weekly.iter().chain(self.dates.values()) {
            let mut s = spans.clone();
            s.sort_unstable();
            if s.iter().any(|(a, b)| a >= b || *b > 1440) {
                return Some("Each range of hours needs an end after its start.".into());
            }
            if s.windows(2).any(|w| w[0].1 > w[1].0) {
                return Some("Two ranges of hours on one day overlap.".into());
            }
        }
        None
    }
}

/// The parts of an event type that decide its times.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Rules {
    pub minutes: u32,
    /// Start times are this far apart.
    pub every: u32,
    pub before: u32,
    pub after: u32,
    /// Minutes of warning before the first bookable time.
    pub notice: u32,
    /// How many days ahead can be booked.
    pub days: u32,
    /// Most bookings of this type in a day; 0 for no limit.
    pub per_day: u32,
    /// Seats at one time. More than one makes it a group event.
    pub seats: u32,
}

impl Default for Rules {
    fn default() -> Self {
        Rules { minutes: 30, every: 30, before: 0, after: 0, notice: 240, days: 60, per_day: 0, seats: 1 }
    }
}

/// A booking already made. `same`: it is of the event type being asked about.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Taken {
    pub starts: i64,
    pub ends: i64,
    pub same: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Slot {
    pub at: i64,
    pub seats: u32,
}

/// Local minutes on a date as an instant. A time the clocks skip has none; one they
/// repeat is the first.
fn instant(tz: Tz, day: NaiveDate, minute: u32) -> Option<i64> {
    let day = day.checked_add_days(Days::new((minute / 1440) as u64))?;
    match tz.from_local_datetime(&day.and_hms_opt((minute % 1440) / 60, minute % 60, 0)?) {
        LocalResult::Single(t) | LocalResult::Ambiguous(t, _) => Some(t.timestamp()),
        LocalResult::None => None,
    }
}

/// The date an instant falls on for the host.
fn date_of(tz: Tz, t: i64) -> NaiveDate {
    Utc.timestamp_opt(t, 0).single().unwrap_or_default().with_timezone(&tz).date_naive()
}

/// Every bookable start in `[from, to)`, in order.
pub fn open(s: &Schedule, r: &Rules, from: i64, to: i64, now: i64, busy: &[(i64, i64)], taken: &[Taken]) -> Vec<Slot> {
    let Ok(tz) = s.tz.parse::<Tz>() else { return vec![] };
    if r.minutes == 0 || from >= to {
        return vec![];
    }
    let (len, step) = (r.minutes as i64 * 60, r.every.max(5) as i64 * 60);
    let (before, after) = (r.before as i64 * 60, r.after as i64 * 60);
    let last = date_of(tz, now).checked_add_days(Days::new(r.days as u64)).unwrap_or(NaiveDate::MAX);
    let earliest = now + r.notice as i64 * 60;
    let mut day = date_of(tz, from.max(earliest));
    let end = date_of(tz, to).min(last);
    let mut out = vec![];
    while day <= end {
        let made = taken.iter().filter(|t| t.same && date_of(tz, t.starts) == day).count() as u32;
        let full = r.per_day > 0 && made >= r.per_day;
        let spans = s.dates.get(&day).unwrap_or(&s.weekly[day.weekday().num_days_from_sunday() as usize]);
        for (a, b) in spans.iter().filter(|_| !full) {
            // A range that starts inside the skipped hour starts when the clocks land.
            let start = (*a..*b).step_by(15).find_map(|m| instant(tz, day, m));
            let (Some(mut at), Some(stop)) = (start, instant(tz, day, *b)) else { continue };
            while at + len <= stop {
                let (x, y) = (at - before, at + len + after);
                let mut seated = 0;
                let clash = busy.iter().any(|(p, q)| *p < y && x < *q)
                    || taken.iter().any(|t| {
                        if t.same && t.starts == at && r.seats > 1 {
                            seated += 1;
                            return false;
                        }
                        t.starts < y && x < t.ends
                    });
                if !clash && seated < r.seats && at >= earliest && at >= from && at < to {
                    out.push(Slot { at, seats: r.seats - seated });
                }
                at += step;
            }
        }
        let Some(next) = day.succ_opt() else { break };
        day = next;
    }
    out.sort_unstable_by_key(|s| s.at);
    out.dedup_by_key(|s| s.at);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> i64 {
        chrono::DateTime::parse_from_rfc3339(s).unwrap().timestamp()
    }
    fn ny(spans: Vec<Span>) -> Schedule {
        Schedule { tz: "America/New_York".into(), weekly: std::array::from_fn(|_| spans.clone()), ..Default::default() }
    }
    fn rules() -> Rules {
        Rules { notice: 0, days: 400, ..Default::default() }
    }
    fn times(s: &Schedule, r: &Rules, day: &str, busy: &[(i64, i64)], taken: &[Taken]) -> Vec<String> {
        let from = at(&format!("{day}T00:00:00Z")) + 4 * 3600;
        let tz: Tz = s.tz.parse().unwrap();
        open(s, r, from, from + 86400, from - 86400 * 2, busy, taken).iter()
            .map(|x| Utc.timestamp_opt(x.at, 0).unwrap().with_timezone(&tz).format("%H:%M").to_string()).collect()
    }

    #[test]
    fn hours_are_the_hosts_and_a_meeting_ends_inside_them() {
        let s = ny(vec![(660, 780)]);
        assert_eq!(times(&s, &rules(), "2027-01-05", &[], &[]), ["11:00", "11:30", "12:00", "12:30"]);
        assert_eq!(times(&s, &Rules { minutes: 60, ..rules() }, "2027-01-05", &[], &[]), ["11:00", "11:30", "12:00"]);
    }

    #[test]
    fn buffers_keep_a_gap_on_both_sides() {
        let s = ny(vec![(540, 720)]);
        let busy = [(at("2027-01-05T10:00:00-05:00"), at("2027-01-05T10:30:00-05:00"))];
        assert_eq!(times(&s, &rules(), "2027-01-05", &busy, &[]), ["09:00", "09:30", "10:30", "11:00", "11:30"]);
        let r = Rules { before: 15, after: 15, ..rules() };
        assert_eq!(times(&s, &r, "2027-01-05", &busy, &[]), ["09:00", "11:00", "11:30"]);
    }

    #[test]
    fn the_night_the_clocks_change_offers_real_times_once() {
        let s = ny(vec![(60, 240)]);
        // Forward: 2:00 to 3:00 does not exist.
        assert_eq!(times(&s, &rules(), "2027-03-14", &[], &[]), ["01:00", "01:30", "03:00", "03:30"]);
        // Back: 1:00 to 2:00 happens twice, and each instant is offered once.
        let all = times(&s, &rules(), "2027-11-07", &[], &[]);
        assert_eq!(all, ["01:00", "01:30", "01:00", "01:30", "02:00", "02:30", "03:00", "03:30"]);
        assert_eq!(times(&ny(vec![(150, 240)]), &rules(), "2027-03-14", &[], &[]), ["03:00", "03:30"], "a range opening in the skipped hour");
    }

    #[test]
    fn a_group_event_fills_seat_by_seat_and_still_blocks_others() {
        let s = ny(vec![(600, 660)]);
        let r = Rules { seats: 3, ..rules() };
        let b = Taken { starts: at("2027-01-05T10:00:00-05:00"), ends: at("2027-01-05T10:30:00-05:00"), same: true };
        let from = at("2027-01-05T00:00:00-05:00");
        let got = open(&s, &r, from, from + 86400, from - 86400, &[], &[b, b]);
        assert_eq!(got[0], Slot { at: b.starts, seats: 1 });
        assert_eq!(open(&s, &r, from, from + 86400, from - 86400, &[], &[b, b, b])[0].at, b.ends, "full");
        assert_eq!(times(&s, &r, "2027-01-05", &[], &[Taken { same: false, ..b }]), ["10:30"], "another type's booking blocks it");
    }

    #[test]
    fn notice_range_date_hours_and_the_daily_limit() {
        let mut s = ny(vec![(540, 660)]);
        let now = at("2027-01-05T09:10:00-05:00");
        let hm = |r: &Rules, s: &Schedule, t: &[Taken]| open(s, r, now - 86400, now + 86400 * 5, now, &[], t).len();
        assert_eq!(hm(&Rules { notice: 60, days: 0, ..rules() }, &s, &[]), 1, "only 10:30 is an hour away");
        assert_eq!(hm(&Rules { days: 1, ..rules() }, &s, &[]), 3 + 4);
        s.dates.insert("2027-01-06".parse().unwrap(), vec![]);
        assert_eq!(hm(&Rules { days: 1, ..rules() }, &s, &[]), 3, "a day off");
        let b = Taken { starts: at("2027-01-05T09:00:00-05:00"), ends: at("2027-01-05T09:30:00-05:00"), same: true };
        assert_eq!(hm(&Rules { days: 0, per_day: 1, ..rules() }, &s, &[b]), 0);
    }

    #[test]
    fn bad_hours_are_named() {
        assert!(ny(vec![(600, 540)]).problem().is_some());
        assert!(ny(vec![(540, 660), (600, 700)]).problem().unwrap().contains("overlap"));
        assert!(Schedule { tz: "Mars/Base".into(), ..Default::default() }.problem().is_some());
        assert_eq!(Schedule::default().problem(), None);
    }
}
