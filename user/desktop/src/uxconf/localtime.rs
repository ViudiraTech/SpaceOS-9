/*
 *
 *       user/desktop/src/uxconf/localtime.rs
 *       POSIX TZ rules and local time without touching the process environment
 *
 *       2026/12/19 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! The desktop shows the time of the zone chosen in its settings, which may
//! differ from the system zone in /etc/localtime. Setting `TZ` with
//! `setenv(3)` and calling `tzset(3)` would race with every other thread of
//! the process that reads the environment (`std::env::set_var` is unsafe for
//! that reason since Rust 2024), so the zone's POSIX TZ rule (the TZif
//! footer, see [`super::posix_tz_for_zone`]) is evaluated here instead.
//!
//! Rule syntax (POSIX.1-2017 §8.3, as used in TZif footers per RFC 8536):
//! `std offset [dst [offset] [,start[/time],end[/time]]]`, where names are
//! letters or `<...>`, offsets are `[+-]hh[:mm[:ss]]` west of UTC, and dates
//! are `Jn` (1..=365, no Feb 29), `n` (0..=365) or `Mm.w.d`.

use std::sync::RwLock;

/// Broken-down local time, like the fields of `struct tm` the desktop uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalTime {
    pub year: i32,
    /// 1..=12
    pub month: i32,
    /// 1..=31
    pub day: i32,
    pub hour: i32,
    pub minute: i32,
    pub second: i32,
    /// 0 = Sunday
    pub weekday: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DateRule {
    /// `Jn`: day 1..=365, February 29 never counted.
    Julian1(u16),
    /// `n`: day 0..=365, February 29 counted in leap years.
    Julian0(u16),
    /// `Mm.w.d`: day `d` (0 = Sunday) of week `w` (5 = last) of month `m`.
    Month { month: u8, week: u8, weekday: u8 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Transition {
    date: DateRule,
    /// Seconds after local midnight; may be negative or past 24h (RFC 8536).
    time: i64,
}

/// A parsed POSIX TZ rule. Offsets are seconds east of UTC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PosixTz {
    std_offset: i64,
    dst: Option<(i64, Transition, Transition)>,
}

struct Cursor<'a> {
    text: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn peek(&self) -> Option<u8> {
        self.text.get(self.at).copied()
    }

    fn eat(&mut self, byte: u8) -> bool {
        if self.peek() == Some(byte) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn number(&mut self) -> Option<i64> {
        let start = self.at;
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.at += 1;
        }
        std::str::from_utf8(&self.text[start..self.at])
            .ok()?
            .parse()
            .ok()
    }

    /// `<...>` or three or more letters.
    fn name(&mut self) -> Option<()> {
        if self.eat(b'<') {
            while self.peek()? != b'>' {
                self.at += 1;
            }
            self.at += 1;
            return Some(());
        }
        let start = self.at;
        while self.peek().is_some_and(|b| b.is_ascii_alphabetic()) {
            self.at += 1;
        }
        (self.at - start >= 3).then_some(())
    }

    /// `[+-]hh[:mm[:ss]]` as signed seconds.
    fn hms(&mut self) -> Option<i64> {
        let negative = if self.eat(b'-') {
            true
        } else {
            self.eat(b'+');
            false
        };
        let mut seconds = self.number()? * 3600;
        if self.eat(b':') {
            seconds += self.number()? * 60;
            if self.eat(b':') {
                seconds += self.number()?;
            }
        }
        Some(if negative { -seconds } else { seconds })
    }

    fn transition(&mut self) -> Option<Transition> {
        let date = if self.eat(b'J') {
            DateRule::Julian1(
                u16::try_from(self.number()?)
                    .ok()
                    .filter(|d| (1..=365).contains(d))?,
            )
        } else if self.eat(b'M') {
            let month = u8::try_from(self.number()?)
                .ok()
                .filter(|m| (1..=12).contains(m))?;
            self.eat(b'.').then_some(())?;
            let week = u8::try_from(self.number()?)
                .ok()
                .filter(|w| (1..=5).contains(w))?;
            self.eat(b'.').then_some(())?;
            let weekday = u8::try_from(self.number()?).ok().filter(|d| *d <= 6)?;
            DateRule::Month {
                month,
                week,
                weekday,
            }
        } else {
            DateRule::Julian0(u16::try_from(self.number()?).ok().filter(|d| *d <= 365)?)
        };
        let time = if self.eat(b'/') {
            self.hms()?
        } else {
            2 * 3600
        };
        Some(Transition { date, time })
    }
}

impl PosixTz {
    pub fn parse(rule: &str) -> Option<Self> {
        let mut cursor = Cursor {
            text: rule.trim().as_bytes(),
            at: 0,
        };
        cursor.name()?;
        let std_offset = -cursor.hms()?;
        if cursor.peek().is_none() {
            return Some(Self {
                std_offset,
                dst: None,
            });
        }
        cursor.name()?;
        let dst_offset = match cursor.peek() {
            Some(b',') | None => std_offset + 3600,
            _ => -cursor.hms()?,
        };
        let (start, end) = if cursor.eat(b',') {
            let start = cursor.transition()?;
            cursor.eat(b',').then_some(())?;
            (start, cursor.transition()?)
        } else {
            // POSIX leaves rule-less DST implementation-defined; glibc and
            // musl use the current US rules.
            (
                Transition {
                    date: DateRule::Month {
                        month: 3,
                        week: 2,
                        weekday: 0,
                    },
                    time: 7200,
                },
                Transition {
                    date: DateRule::Month {
                        month: 11,
                        week: 1,
                        weekday: 0,
                    },
                    time: 7200,
                },
            )
        };
        if cursor.peek().is_some() {
            return None;
        }
        Some(Self {
            std_offset,
            dst: Some((dst_offset, start, end)),
        })
    }

    /// Seconds east of UTC in effect at `unix`.
    pub fn offset_at(&self, unix: i64) -> i64 {
        let Some((dst_offset, start, end)) = self.dst else {
            return self.std_offset;
        };
        let year = civil_from_days((unix + self.std_offset).div_euclid(86_400)).0;
        // Both transitions are given in the local time then in effect.
        let start = transition_day(year, start.date) * 86_400 + start.time - self.std_offset;
        let end = transition_day(year, end.date) * 86_400 + end.time - dst_offset;
        let in_dst = if start < end {
            unix >= start && unix < end
        } else {
            // Southern hemisphere: DST spans the turn of the year.
            !(unix >= end && unix < start)
        };
        if in_dst { dst_offset } else { self.std_offset }
    }

    pub fn local(&self, unix: i64) -> LocalTime {
        broken_down(unix + self.offset_at(unix))
    }
}

fn is_leap(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

/// Days since 1970-01-01 of a proleptic Gregorian date (H. Hinnant).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if month <= 2 {
            yoe + era * 400 + 1
        } else {
            yoe + era * 400
        },
        month,
        day,
    )
}

/// Day (since the epoch) a transition rule names in `year`.
fn transition_day(year: i64, rule: DateRule) -> i64 {
    let jan1 = days_from_civil(year, 1, 1);
    match rule {
        DateRule::Julian1(day) => {
            let day = i64::from(day);
            jan1 + day - 1 + i64::from(is_leap(year) && day >= 60)
        }
        DateRule::Julian0(day) => jan1 + i64::from(day),
        DateRule::Month {
            month,
            week,
            weekday,
        } => {
            let first = days_from_civil(year, i64::from(month), 1);
            // 1970-01-01 was a Thursday (4).
            let first_weekday = (first + 4).rem_euclid(7);
            let mut day = first
                + (i64::from(weekday) - first_weekday).rem_euclid(7)
                + 7 * (i64::from(week) - 1);
            let next_month = if month == 12 {
                days_from_civil(year + 1, 1, 1)
            } else {
                days_from_civil(year, i64::from(month) + 1, 1)
            };
            while day >= next_month {
                day -= 7;
            }
            day
        }
    }
}

fn broken_down(local_seconds: i64) -> LocalTime {
    let days = local_seconds.div_euclid(86_400);
    let secs = local_seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    LocalTime {
        year: year as i32,
        month: month as i32,
        day: day as i32,
        hour: (secs / 3600) as i32,
        minute: (secs / 60 % 60) as i32,
        second: (secs % 60) as i32,
        weekday: (days + 4).rem_euclid(7) as i32,
    }
}

/// The zone the desktop follows; `None` means the system zone.
static DESKTOP_ZONE: RwLock<Option<PosixTz>> = RwLock::new(None);

/// Follow IANA zone `tz` (e.g. "Asia/Shanghai") in this process. An unknown
/// or empty zone returns to the system zone.
pub fn set_desktop_zone(tz: &str) {
    let rule = (!tz.is_empty())
        .then(|| PosixTz::parse(&super::posix_tz_for_zone(tz)))
        .flatten();
    *DESKTOP_ZONE.write().unwrap_or_else(|e| e.into_inner()) = rule;
}

/// The local time now, in the desktop's zone or else the system zone.
pub fn now() -> LocalTime {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    at(unix)
}

/// `unix` in the desktop's zone or else the system zone.
pub fn at(unix: i64) -> LocalTime {
    if let Some(zone) = *DESKTOP_ZONE.read().unwrap_or_else(|e| e.into_inner()) {
        return zone.local(unix);
    }
    system_local(unix)
}

/// The system zone through libc, which reads /etc/localtime; the process
/// environment is never modified, so this does not race with it.
fn system_local(unix: i64) -> LocalTime {
    // SAFETY: localtime_r writes only the caller's zero-initialized `tm`.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&unix, &mut tm);
        tm
    };
    LocalTime {
        year: tm.tm_year + 1900,
        month: tm.tm_mon + 1,
        day: tm.tm_mday,
        hour: tm.tm_hour,
        minute: tm.tm_min,
        second: tm.tm_sec,
        weekday: tm.tm_wday,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(year: i64, month: i64, day: i64, hour: i64, minute: i64) -> i64 {
        days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60
    }

    #[test]
    fn civil_round_trip() {
        for days in [-719_468, -1, 0, 1, 11_016, 19_723, 20_000, 2_932_896] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(days_from_civil(2024, 2, 29)), (2024, 2, 29));
    }

    #[test]
    fn fixed_offset_zones() {
        let shanghai = PosixTz::parse("CST-8").unwrap();
        let local = shanghai.local(utc(2026, 12, 19, 16, 30));
        assert_eq!(
            (local.year, local.month, local.day, local.hour, local.minute),
            (2026, 12, 20, 0, 30)
        );
        assert_eq!(local.weekday, 0); // Sunday
        let quoted = PosixTz::parse("<+0545>-5:45").unwrap();
        assert_eq!(quoted.offset_at(0), 5 * 3600 + 45 * 60);
        assert_eq!(PosixTz::parse("UTC0").unwrap().offset_at(1_700_000_000), 0);
    }

    #[test]
    fn new_york_switches_on_the_us_rule() {
        let ny = PosixTz::parse("EST5EDT,M3.2.0,M11.1.0").unwrap();
        // 2026: DST from Sunday March 8 02:00 EST to Sunday November 1 02:00 EDT.
        assert_eq!(ny.offset_at(utc(2026, 3, 8, 6, 59)), -5 * 3600);
        assert_eq!(ny.offset_at(utc(2026, 3, 8, 7, 0)), -4 * 3600);
        assert_eq!(ny.offset_at(utc(2026, 11, 1, 5, 59)), -4 * 3600);
        assert_eq!(ny.offset_at(utc(2026, 11, 1, 6, 0)), -5 * 3600);
        // Without explicit rules the same US rules apply.
        assert_eq!(PosixTz::parse("EST5EDT").unwrap(), ny);
    }

    #[test]
    fn london_uses_last_sunday_rules() {
        let london = PosixTz::parse("GMT0BST,M3.5.0/1,M10.5.0").unwrap();
        // 2026: March 29 01:00 GMT to October 25 02:00 BST (01:00 UTC).
        assert_eq!(london.offset_at(utc(2026, 3, 29, 0, 59)), 0);
        assert_eq!(london.offset_at(utc(2026, 3, 29, 1, 0)), 3600);
        assert_eq!(london.offset_at(utc(2026, 10, 25, 0, 59)), 3600);
        assert_eq!(london.offset_at(utc(2026, 10, 25, 1, 0)), 0);
    }

    #[test]
    fn southern_hemisphere_dst_wraps_the_year() {
        let sydney = PosixTz::parse("AEST-10AEDT,M10.1.0,M4.1.0/3").unwrap();
        // DST in January, standard time in July.
        assert_eq!(sydney.offset_at(utc(2026, 1, 15, 0, 0)), 11 * 3600);
        assert_eq!(sydney.offset_at(utc(2026, 7, 15, 0, 0)), 10 * 3600);
        // 2026-04-05 03:00 AEDT = 2026-04-04 16:00 UTC ends DST.
        assert_eq!(sydney.offset_at(utc(2026, 4, 4, 15, 59)), 11 * 3600);
        assert_eq!(sydney.offset_at(utc(2026, 4, 4, 16, 0)), 10 * 3600);
    }

    #[test]
    fn julian_dates_and_extended_times() {
        // J60 is March 1 even in leap years; 60 counts February 29.
        assert_eq!(
            transition_day(2024, DateRule::Julian1(60)),
            days_from_civil(2024, 3, 1)
        );
        assert_eq!(
            transition_day(2024, DateRule::Julian0(59)),
            days_from_civil(2024, 2, 29)
        );
        // RFC 8536 allows hours beyond 24 and negative times.
        let rule = PosixTz::parse("<-03>3<-02>,M3.5.0/-2,M10.5.0/-1").unwrap();
        assert!(rule.dst.is_some());
        assert!(PosixTz::parse("XX5").is_none());
        assert!(PosixTz::parse("EST5EDT,M13.1.0,M11.1.0").is_none());
    }
}
