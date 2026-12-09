//! UTC instants at microsecond precision, read and written the way Python's `datetime` does.

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

const MICROS_PER_SECOND: i64 = 1_000_000;
const MICROS_PER_DAY: i64 = 86_400 * MICROS_PER_SECOND;

/// One UTC instant, in microseconds since the Unix epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Instant(i64);

impl Instant {
    pub const fn from_micros(micros: i64) -> Self {
        Self(micros)
    }

    pub const fn micros(self) -> i64 {
        self.0
    }

    /// The wall clock now. A clock before the epoch reads as the epoch.
    pub fn now() -> Self {
        let since = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Self(i64::try_from(since.as_micros()).unwrap_or(i64::MAX))
    }

    /// The instant one microsecond later: Python's `_REVISION_STEP`.
    pub const fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }

    /// Microseconds from `earlier` to `self`.
    pub const fn since(self, earlier: Self) -> i64 {
        self.0.saturating_sub(earlier.0)
    }

    /// Python's `parse_stored_datetime` for a string: `datetime.fromisoformat`, with a naive
    /// value read as UTC. `None` when the text is not an ISO 8601 date and time.
    pub fn parse(text: &str) -> Option<Self> {
        let bytes = text.as_bytes();
        if bytes.len() < 10 || !matches!(bytes.get(10), None | Some(b'T' | b' ')) {
            return None;
        }
        let year = digits(bytes, 0, 4)?;
        let month = digits(bytes, 5, 2)?;
        let day = digits(bytes, 8, 2)?;
        if bytes[4] != b'-' || bytes[7] != b'-' || year < 1 || !(1..=12).contains(&month) {
            return None;
        }
        if day < 1 || day > days_in_month(year, month) {
            return None;
        }
        let (of_day, offset) = match bytes.get(11..) {
            None => (0, 0),
            Some(time) => parse_time(time)?,
        };
        Some(Self(
            days_from_civil(year, month, day) * MICROS_PER_DAY + of_day - offset,
        ))
    }
}

/// Python's `datetime.isoformat()` for a UTC value: `YYYY-MM-DDTHH:MM:SS+00:00`, with a
/// six-digit fraction only when the microseconds are not zero.
impl fmt::Display for Instant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let days = self.0.div_euclid(MICROS_PER_DAY);
        let of_day = self.0.rem_euclid(MICROS_PER_DAY);
        let (year, month, day) = civil_from_days(days);
        let seconds = of_day / MICROS_PER_SECOND;
        let micros = of_day % MICROS_PER_SECOND;
        write!(
            f,
            "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}",
            seconds / 3_600,
            seconds / 60 % 60,
            seconds % 60
        )?;
        if micros != 0 {
            write!(f, ".{micros:06}")?;
        }
        f.write_str("+00:00")
    }
}

/// `HH:MM[:SS[.f{1,6}]]` then an optional `Z` or `±HH:MM[:SS]` zone: the microseconds into
/// the day and the zone's offset in microseconds.
fn parse_time(time: &[u8]) -> Option<(i64, i64)> {
    let zone = time
        .iter()
        .position(|&c| matches!(c, b'Z' | b'+' | b'-'))
        .unwrap_or(time.len());
    let (clock, zone) = time.split_at(zone);
    let hour = digits(clock, 0, 2)?;
    let minute = digits(clock, 3, 2)?;
    if clock.get(2) != Some(&b':') || hour > 23 || minute > 59 {
        return None;
    }
    let mut micros = (hour * 3_600 + minute * 60) * MICROS_PER_SECOND;
    if clock.len() > 5 {
        let second = digits(clock, 6, 2)?;
        if clock[5] != b':' || second > 59 {
            return None;
        }
        micros += second * MICROS_PER_SECOND;
        if clock.len() > 8 {
            let fraction = &clock[9..];
            if !matches!(clock[8], b'.' | b',') || fraction.is_empty() || fraction.len() > 6 {
                return None;
            }
            let value = digits(fraction, 0, fraction.len())?;
            micros += value * 10_i64.pow(6 - u32::try_from(fraction.len()).ok()?);
        }
    }
    let offset = match zone {
        [] | [b'Z'] => 0,
        [sign @ (b'+' | b'-'), rest @ ..] => {
            let (hours, minutes) = (digits(rest, 0, 2)?, digits(rest, 3, 2)?);
            let seconds = match rest.len() {
                5 => 0,
                8 if rest[5] == b':' => digits(rest, 6, 2)?,
                _ => return None,
            };
            if rest[2] != b':' || hours > 23 || minutes > 59 || seconds > 59 {
                return None;
            }
            let offset = (hours * 3_600 + minutes * 60 + seconds) * MICROS_PER_SECOND;
            if *sign == b'-' { -offset } else { offset }
        }
        _ => return None,
    };
    Some((micros, offset))
}

fn digits(bytes: &[u8], start: usize, len: usize) -> Option<i64> {
    let slice = bytes.get(start..start + len)?;
    slice.iter().try_fold(0_i64, |value, &c| {
        c.is_ascii_digit().then(|| value * 10 + i64::from(c - b'0'))
    })
}

fn is_leap(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if is_leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days since the Unix epoch for a proleptic Gregorian date (H. Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let shifted = if month <= 2 { year - 1 } else { year };
    let era = shifted.div_euclid(400);
    let year_of_era = shifted - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// H. Hinnant's `civil_from_days`.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    (year_of_era + era * 400 + i64::from(month <= 2), month, day)
}
