//! The instant CPython 3.14's `datetime.fromisoformat` names, the interpreter the daemon runs
//! (Lib/_pydatetime.py: `_find_isoformat_datetime_separator`, `_parse_isoformat_date`,
//! `_parse_hh_mm_ss_ff`, `_parse_isoformat_time` and `datetime.fromisoformat`, whose C
//! counterparts in Modules/_datetimemodule.c are what actually run), for the reuse fence's expiry
//! comparison (managed_credentials.py:526, R46). Expectations were read from CPython 3.14.3.
//!
//! The grammar is CPython's, quirks included: basic and extended calendar and ISO week dates, any
//! single separator character, `HH[:MM[:SS[{.,}fraction]]]` with the fraction truncated to
//! microseconds and allowed only after the seconds, `T24:00` (all lower fields zero) as midnight
//! of the next day, and a `Z` or `±HH[[:]MM[[:]SS[{.,}ffffff]]]` offset strictly inside ±24 hours.
//! Only the separator may be non-ASCII. A value without an offset is naive and never equals an
//! aware expiry (Python's `!=` answers True), so it yields no instant, as does every string Python
//! refuses.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MICROS_PER_SECOND: i64 = 1_000_000;
const MICROS_PER_DAY: i64 = 86_400 * MICROS_PER_SECOND;

/// The UTC instant `datetime.fromisoformat(text)` names, or `None` where Python raises, where the
/// value is naive, or where the instant precedes the Unix epoch (no binding expiry does).
pub(super) fn fromisoformat_instant(text: &str) -> Option<SystemTime> {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() < 7 {
        return None;
    }
    let at = separator(&chars)?;
    let date = ascii(chars.get(..at)?)?;
    let time = ascii(chars.get(at + 1..)?)?;
    let days = parse_date(&date)?;
    let (of_day, offset) = parse_time(&time)?;
    // `T24:00` rolls to the next day, which the constructor still bounds by 9999-12-31.
    if of_day == MICROS_PER_DAY && days >= days_from_civil(9_999, 12, 31) {
        return None;
    }
    let micros = days * MICROS_PER_DAY + of_day - offset;
    Some(UNIX_EPOCH + Duration::from_micros(u64::try_from(micros).ok()?))
}

/// `_find_isoformat_datetime_separator`, by character index.
fn separator(chars: &[char]) -> Option<usize> {
    let len = chars.len();
    if len == 7 {
        return Some(7);
    }
    if chars[4] == '-' {
        if chars[5] != 'W' {
            return Some(10);
        }
        if len > 8 && chars[8] == '-' {
            if len == 9 {
                return None;
            }
            if len > 10 && chars[10].is_ascii_digit() {
                return Some(8);
            }
            return Some(10);
        }
        return Some(8);
    }
    if chars[4] == 'W' {
        let digits = chars[7..].iter().take_while(|c| c.is_ascii_digit()).count();
        let end = 7 + digits;
        if end < 9 {
            return Some(end);
        }
        return Some(if end % 2 == 0 { 7 } else { 8 });
    }
    Some(8)
}

fn ascii(chars: &[char]) -> Option<Vec<u8>> {
    chars
        .iter()
        .map(|&c| u8::try_from(c).ok().filter(u8::is_ascii))
        .collect()
}

/// The byte at `at`, reading past the end as the C string's terminating NUL.
fn byte(text: &[u8], at: usize) -> u8 {
    text.get(at).copied().unwrap_or(0)
}

/// `parse_digits`: exactly `count` ASCII digits at `at`.
fn digits(text: &[u8], at: usize, count: usize) -> Option<i64> {
    (at..at + count).try_fold(0_i64, |value, index| {
        let digit = byte(text, index);
        digit
            .is_ascii_digit()
            .then(|| value * 10 + i64::from(digit - b'0'))
    })
}

/// `parse_isoformat_date` followed by the `datetime` constructor's range checks: days since the
/// Unix epoch.
fn parse_date(date: &[u8]) -> Option<i64> {
    let year = digits(date, 0, 4)?;
    let separated = byte(date, 4) == b'-';
    let mut at = 4 + usize::from(separated);
    let days = if byte(date, at) == b'W' {
        at += 1;
        let week = digits(date, at, 2)?;
        at += 2;
        let mut weekday = 1;
        if at < date.len() {
            if separated {
                if byte(date, at) != b'-' {
                    return None;
                }
                at += 1;
            }
            weekday = digits(date, at, 1)?;
        }
        iso_week_days(year, week, weekday)?
    } else {
        let month = digits(date, at, 2)?;
        at += 2;
        if separated {
            if byte(date, at) != b'-' {
                return None;
            }
            at += 1;
        }
        let day = digits(date, at, 2)?;
        if !(1..=12).contains(&month) || !(1..=days_in_month(year, month)).contains(&day) {
            return None;
        }
        days_from_civil(year, month, day)
    };
    (days_from_civil(1, 1, 1)..=days_from_civil(9_999, 12, 31))
        .contains(&days)
        .then_some(days)
}

/// `iso_to_ymd`, as days since the Unix epoch.
fn iso_week_days(year: i64, week: i64, weekday: i64) -> Option<i64> {
    if !(1..=9_999).contains(&year) {
        return None;
    }
    if !(1..53).contains(&week) {
        // A year has 53 ISO weeks when it starts on a Thursday, or on a Wednesday in a leap year.
        let first = weekday_of(days_from_civil(year, 1, 1));
        if week != 53 || !(first == 3 || (first == 2 && is_leap(year))) {
            return None;
        }
    }
    if !(1..8).contains(&weekday) {
        return None;
    }
    let january_4 = days_from_civil(year, 1, 4);
    let week_1_monday = january_4 - weekday_of(january_4);
    Some(week_1_monday + (week - 1) * 7 + (weekday - 1))
}

/// Monday is 0; 1970-01-01 was a Thursday.
fn weekday_of(days: i64) -> i64 {
    (days + 3).rem_euclid(7)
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

/// `parse_isoformat_time` with the constructor's checks: the microseconds into the day (a whole
/// day for `T24:00`) and the UTC offset in microseconds, or `None` for a naive or refused time.
fn parse_time(time: &[u8]) -> Option<(i64, i64)> {
    let zone = time.iter().position(|&c| matches!(c, b'Z' | b'+' | b'-'))?;
    let clock = parse_hh_mm_ss_ff(time, 0, zone)?;
    let [hour, minute, second, micro] = clock.fields;
    if hour == 24 {
        // "minute, second, and microsecond must be 0 when hour is 24".
        if minute != 0 || second != 0 || micro != 0 {
            return None;
        }
    } else if hour > 24 || minute >= 60 || second >= 60 {
        return None;
    }
    let of_day = (hour * 3_600 + minute * 60 + second) * MICROS_PER_SECOND + micro;
    let offset = if time[zone] == b'Z' {
        if byte(time, zone + 1) != 0 {
            return None;
        }
        0
    } else {
        let parsed = parse_hh_mm_ss_ff(time, zone + 1, time.len())?;
        if parsed.trailing {
            return None;
        }
        let [hour, minute, second, micro] = parsed.fields;
        let sign = if time[zone] == b'-' { -1 } else { 1 };
        let seconds = hour * 3_600 + minute * 60 + second;
        // CPython's C parser answers UTC for zero whole seconds, whatever the fraction.
        let micro = if seconds == 0 { 0 } else { micro };
        let offset = sign * (seconds * MICROS_PER_SECOND + micro);
        // `timezone()` requires -24h < offset < 24h.
        if offset.abs() >= MICROS_PER_DAY {
            return None;
        }
        offset
    };
    Some((of_day, offset))
}

struct Clock {
    fields: [i64; 4],
    /// The C parser's positive return: input remained after the parsed fields.
    trailing: bool,
}

/// `parse_hh_mm_ss_ff` over `text[start..end]`, with 3.14's checks: a decimal mark only after the
/// seconds, and no separator after them.
fn parse_hh_mm_ss_ff(text: &[u8], start: usize, end: usize) -> Option<Clock> {
    let mut fields = [0_i64; 4];
    let mut at = start;
    let mut separated = true;
    for (index, field) in fields.iter_mut().take(3).enumerate() {
        *field = digits(text, at, 2)?;
        at += 2;
        let next = byte(text, at);
        at += 1;
        if index == 0 {
            separated = next == b':';
        }
        if at >= end {
            return Some(Clock {
                fields,
                trailing: next != 0,
            });
        }
        if separated && next == b':' {
            if index == 2 {
                return None;
            }
            continue;
        }
        if next == b'.' || next == b',' {
            if index < 2 {
                return None;
            }
            break;
        }
        if separated {
            return None;
        }
        at -= 1;
    }
    let remaining = end - at;
    let count = remaining.min(6);
    let fraction = digits(text, at, count)?;
    fields[3] = fraction * 10_i64.pow(u32::try_from(6 - count).ok()?);
    at += count;
    while byte(text, at).is_ascii_digit() {
        at += 1;
    }
    Some(Clock {
        fields,
        trailing: byte(text, at) != 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-02T10:00:00+00:00.
    const BASE: u64 = 1_796_205_600;

    fn instant(seconds: u64, micros: u64) -> Option<SystemTime> {
        Some(UNIX_EPOCH + Duration::from_secs(seconds) + Duration::from_micros(micros))
    }

    /// Each expectation in this module was read from CPython 3.14.3's `datetime.fromisoformat`,
    /// the interpreter the daemon runs.
    #[test]
    fn accepted_spellings_match_python() {
        let rows: &[(&str, Option<SystemTime>)] = &[
            ("2026-12-02T10:00:00+00:00", instant(BASE, 0)),
            ("2026-12-02T10:00:00.123456Z", instant(BASE, 123_456)),
            ("2026-12-02T15:30:00.123456+05:30", instant(BASE, 123_456)),
            ("2026-12-02T04:29:59-05:30:00.5", instant(BASE - 1, 500_000)),
            ("2026-12-02 10:00:00,1234569+0000", instant(BASE, 123_456)),
            ("20261202T100000Z", instant(BASE, 0)),
            ("2026W493T10Z", instant(BASE, 0)),
            ("2026-W49-3\u{e9}10:00:00Z", instant(BASE, 0)),
            ("2026-W49T10:00Z", instant(1_796_032_800, 0)),
            ("2026-12-02T10:00 +00:00", instant(BASE, 0)),
            ("2026-12-02T10:00Q+00:00", instant(BASE, 0)),
            ("2026-12-02T10:00:00.Z", instant(BASE, 0)),
            ("2026-12-02T10:00:00.1234567x+00:00", instant(BASE, 123_456)),
            ("2026-12-02T10:00:00+05:60", instant(1_796_184_000, 0)),
            (
                "2026-12-02T10:00:00-23:59:59.999999",
                instant(1_796_291_999, 999_999),
            ),
            ("2026-W53-1T10:00:00Z", instant(1_798_452_000, 0)),
            (
                "2026-12-02T10:00:00+05:30:00.1234567",
                instant(1_796_185_799, 876_544),
            ),
            ("2024-02-29T00:00:00Z", instant(1_709_164_800, 0)),
            ("2020-W53-7T00:00:00Z", instant(1_609_632_000, 0)),
        ];
        for (text, expected) in rows {
            assert_eq!(fromisoformat_instant(text), *expected, "{text}");
        }
    }

    /// Python raises for each of these, or yields a naive value that never equals an aware expiry.
    #[test]
    fn refused_spellings_match_python() {
        let rows = [
            "2026-12-02T10:00:00",
            "2026-12-02",
            "2026-12-02T10:00:00z",
            "2026-12-02T10:00:00+24:00",
            "2026-12-02T10:00:60Z",
            "2026-02-29T10:00:00Z",
            "2026-12-02T10:00:00.12x+00:00",
            "2026-12-02T10:00:00.1Q+00:00",
            "2026-12-02T10:00:00  +00:00",
            "2026-12-02T10:00:00+05:",
            "2026-12-02T10:00:00+05:30:00.",
            "2026-12-02T10:00:00Zx",
            "2026-12-02T10:00:00+05:3000",
            "2026-12-02T10:00:00+5:30",
            "2026-W54-1T10:00:00Z",
            "2026-W49-8T10:00:00Z",
            "2026-W493T10:00:00Z",
            "0000-12-02T10:00:00Z",
            "2026-12-02T\u{ff11}0:00:00Z",
            "not an isoformat instant",
            "",
        ];
        for text in rows {
            assert_eq!(fromisoformat_instant(text), None, "{text}");
        }
    }

    /// 3.14 reads `T24:00` (minute, second and fraction all zero) as midnight of the next day; any
    /// other hour-24 time, or a next day past 9999-12-31, raises.
    #[test]
    fn hour_24_rolls_to_the_next_day_as_python_3_14() {
        let accepted: &[(&str, Option<SystemTime>)] = &[
            ("2026-12-02T24:00:00+00:00", instant(1_796_256_000, 0)),
            ("2026-12-01T24:00:00+00:00", instant(1_796_169_600, 0)),
            ("2026-12-02T24:00:00Z", instant(1_796_256_000, 0)),
            ("2026-12-31T24:00:00Z", instant(1_798_761_600, 0)),
            ("2026-12-02T24Z", instant(1_796_256_000, 0)),
            ("2026-12-02T2400Z", instant(1_796_256_000, 0)),
            ("2026-12-02T24:00:00,000000Z", instant(1_796_256_000, 0)),
            ("2026-12-02T24:00:00-05:00", instant(1_796_274_000, 0)),
            ("2026-12-02T24:00:00.Z", instant(1_796_256_000, 0)),
            ("2026-02-28T24:00:00Z", instant(1_772_323_200, 0)),
        ];
        for (text, expected) in accepted {
            assert_eq!(fromisoformat_instant(text), *expected, "{text}");
        }
        for text in [
            "9999-12-31T24:00:00Z",
            "2026-02-30T24:00:00Z",
            "2026-12-02T24:00:00.000001Z",
            "2026-12-02T24:00:01Z",
            "2026-12-02T24:01Z",
            "2026-12-02T24:00:00Zx",
        ] {
            assert_eq!(fromisoformat_instant(text), None, "{text}");
        }
    }

    /// 3.14 accepts a decimal mark only after the seconds field, and no field after the seconds,
    /// in the time and in the offset alike.
    #[test]
    fn fraction_only_follows_seconds_as_python_3_14() {
        for text in [
            "2026-12-02T10.5Z",
            "2026-12-02T10:00.5Z",
            "2026-12-02T10,5Z",
            "2026-12-02T1000.5Z",
            "2026-12-02T10:00:00:00+00:00",
            "2026-12-02T100000:00Z",
            "2026-12-02T10:00:00+05.5",
            "2026-12-02T10:00:00+05:30.5",
            "2026-12-02T10:00:00+0530.5",
            "2026-12-02T10:00:00+05:30:00:00",
        ] {
            assert_eq!(fromisoformat_instant(text), None, "{text}");
        }
        let accepted: &[(&str, Option<SystemTime>)] = &[
            (
                "2026-12-02T10:00:00+053000.5",
                instant(1_796_185_799, 500_000),
            ),
            (
                "2026-12-02T10:00:00+05:30:00,5",
                instant(1_796_185_799, 500_000),
            ),
            ("2026-12-02T10:00:00.+00:00", instant(BASE, 0)),
            ("2026-12-02T10:00:00x+00:00", instant(BASE, 0)),
            ("2026-12-02T10Q+00:00", instant(BASE, 0)),
            // The mark or separator is the field's last character, so the end check wins.
            ("2026-12-02T10.Z", instant(BASE, 0)),
            ("2026-12-02T10:00.Z", instant(BASE, 0)),
            ("2026-12-02T10:00:00:Z", instant(BASE, 0)),
        ];
        for (text, expected) in accepted {
            assert_eq!(fromisoformat_instant(text), *expected, "{text}");
        }
    }

    /// CPython reads an offset of zero whole seconds as UTC and drops its fraction.
    #[test]
    fn zero_second_offsets_drop_their_fraction_as_python() {
        for (text, expected) in [
            ("2026-12-02T10:00:00+00:00:00.9", instant(BASE, 0)),
            ("2026-12-02T10:00:00-00:00:00.9", instant(BASE, 0)),
            ("2026-12-02T10+00:00:00.9", instant(BASE, 0)),
            // A nonzero whole-second offset keeps its fraction.
            ("2026-12-02T10:00:00+00:00:01.5", instant(BASE - 2, 500_000)),
            ("2026-12-02T10:00:00-00:00:01.5", instant(BASE + 1, 500_000)),
        ] {
            assert_eq!(fromisoformat_instant(text), expected, "{text}");
        }
    }

    /// Python parses this instant; native has no `SystemTime` before the epoch, and no binding
    /// expiry is there, so the comparison answers unequal either way.
    #[test]
    fn instants_before_the_epoch_yield_none() {
        assert_eq!(fromisoformat_instant("1969-12-31T23:59:59Z"), None);
    }

    #[test]
    fn writer_output_round_trips() {
        let at = UNIX_EPOCH + Duration::from_micros(1_796_205_600_123_456);
        let written = super::super::bootstrap::isoformat(at).expect("isoformat");
        assert_eq!(fromisoformat_instant(&written), Some(at));
    }
}
