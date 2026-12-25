//! `--until` times as `src/gobby/cli/rollback.py` reads and prints them: `+<N>m` or `+<N>h`
//! from now, or Python's `datetime.fromisoformat`, held and printed to the microsecond.

use chrono::{
    DateTime, Datelike, LocalResult, NaiveDate, NaiveDateTime, TimeDelta, TimeZone, Timelike, Utc,
    Weekday,
};
use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};

/// `+<N>m` or `+<N>h` from now.
pub(super) fn relative_until(text: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let count = text.strip_prefix('+')?;
    let (count, minutes) = match count.strip_suffix('h') {
        Some(count) => (count, 60),
        None => (count.strip_suffix('m')?, 1),
    };
    if count.is_empty() {
        return None;
    }
    let count = count.chars().try_fold(0_i64, |value, character| {
        value
            .checked_mul(10)?
            .checked_add(decimal_digit(character)?)
    })?;
    let total = count.checked_mul(minutes)?;
    now.checked_add_signed(TimeDelta::try_minutes(total)?)
}

/// Python's `\d` matches Unicode decimal digits, whose runs contain complete sets of ten.
fn decimal_digit(character: char) -> Option<i64> {
    if let Some(digit) = character.to_digit(10) {
        return Some(i64::from(digit));
    }
    let is_decimal = |value: char| value.general_category() == GeneralCategory::DecimalNumber;
    if !is_decimal(character) {
        return None;
    }
    let code = u32::from(character);
    let mut start = code;
    while char::from_u32(start - 1).is_some_and(is_decimal) {
        start -= 1;
    }
    Some(i64::from((code - start) % 10))
}

/// Python's `datetime.fromisoformat(text).astimezone(UTC)`, a naive time taken as local
/// time (`_datetimemodule.c`). Each character stands for one byte, so only the separator
/// may be any character.
pub(super) fn fromisoformat(text: &str) -> Option<DateTime<Utc>> {
    let bytes: Vec<u8> = text
        .chars()
        .map(|character| {
            u8::try_from(character)
                .ok()
                .filter(u8::is_ascii)
                .unwrap_or(0xff)
        })
        .collect();
    if bytes.len() < 7 {
        return None;
    }
    let separator = separator_position(&bytes)?;
    let date = calendar_date(&bytes, separator)?;
    let (mut clock, micros, offset) = if bytes.len() > separator {
        time_of_day(&bytes, separator + 1, bytes.len())?
    } else {
        ([0; 3], 0, None)
    };
    let mut date = date;
    if clock[0] == 24 {
        if clock[1] != 0 || clock[2] != 0 || micros != 0 {
            return None;
        }
        clock[0] = 0;
        date = date.succ_opt().filter(|next| next.year() <= 9999)?;
    }
    let naive = date.and_hms_micro_opt(clock[0], clock[1], clock[2], micros)?;
    match offset {
        Some(offset) => naive
            .checked_sub_signed(offset)
            .map(|utc| Utc.from_utc_datetime(&utc)),
        None => local_to_utc(naive),
    }
}

/// A naive local time as Python reads it: the first of two, or the offset before a gap.
fn local_to_utc(naive: NaiveDateTime) -> Option<DateTime<Utc>> {
    match chrono::Local.from_local_datetime(&naive) {
        LocalResult::Single(local) | LocalResult::Ambiguous(local, _) => {
            Some(local.with_timezone(&Utc))
        }
        LocalResult::None => {
            let before = chrono::Local
                .from_local_datetime(&naive.checked_sub_signed(TimeDelta::hours(3))?)
                .earliest()?;
            let offset = TimeDelta::seconds(i64::from(before.offset().local_minus_utc()));
            Some(Utc.from_utc_datetime(&naive.checked_sub_signed(offset)?))
        }
    }
}

fn at(bytes: &[u8], index: usize) -> u8 {
    bytes.get(index).copied().unwrap_or(0)
}

/// CPython's `_find_isoformat_datetime_separator`.
fn separator_position(bytes: &[u8]) -> Option<usize> {
    let length = bytes.len();
    if length == 7 {
        return Some(7);
    }
    if at(bytes, 4) == b'-' {
        if at(bytes, 5) != b'W' {
            return Some(10);
        }
        if length < 8 {
            return None;
        }
        if length > 8 && at(bytes, 8) == b'-' {
            if length == 9 {
                return None;
            }
            if length > 10 && at(bytes, 10).is_ascii_digit() {
                return Some(8);
            }
            return Some(10);
        }
        return Some(8);
    }
    if at(bytes, 4) != b'W' {
        return Some(8);
    }
    let mut index = 7;
    while index < length && at(bytes, index).is_ascii_digit() {
        index += 1;
    }
    Some(match index {
        index if index < 9 => index,
        index if index % 2 == 0 => 7,
        _ => 8,
    })
}

fn digits(bytes: &[u8], start: usize, count: usize) -> Option<u32> {
    (start..start + count).try_fold(0_u32, |value, index| {
        let byte = at(bytes, index);
        byte.is_ascii_digit()
            .then(|| value * 10 + u32::from(byte - b'0'))
    })
}

/// CPython's `parse_isoformat_date` over the first `length` bytes.
fn calendar_date(bytes: &[u8], length: usize) -> Option<NaiveDate> {
    let year = i32::try_from(digits(bytes, 0, 4)?).ok()?;
    let dashed = at(bytes, 4) == b'-';
    let mut position = 4 + usize::from(dashed);
    let date = if at(bytes, position) == b'W' {
        position += 1;
        let week = digits(bytes, position, 2)?;
        position += 2;
        let day = if position < length {
            if dashed {
                if at(bytes, position) != b'-' {
                    return None;
                }
                position += 1;
            }
            digits(bytes, position, 1)?
        } else {
            1
        };
        let weekday = Weekday::try_from(u8::try_from(day.checked_sub(1)?).ok()?).ok()?;
        NaiveDate::from_isoywd_opt(year, week, weekday)?
    } else {
        let month = digits(bytes, position, 2)?;
        position += 2;
        if dashed {
            if at(bytes, position) != b'-' {
                return None;
            }
            position += 1;
        }
        NaiveDate::from_ymd_opt(year, month, digits(bytes, position, 2)?)?
    };
    (1..=9999).contains(&date.year()).then_some(date)
}

/// CPython's `parse_isoformat_time` from `start` to `end`: the clock, its microseconds and
/// the UTC offset when one is given.
fn time_of_day(
    bytes: &[u8],
    start: usize,
    end: usize,
) -> Option<([u32; 3], u32, Option<TimeDelta>)> {
    let zone = (start..end)
        .find(|&index| matches!(bytes[index], b'Z' | b'+' | b'-'))
        .unwrap_or(end);
    let (clock, micros, trailing) = clock_fields(bytes, start, zone)?;
    if clock[0] > 24 || clock[1] > 59 || clock[2] > 59 {
        return None;
    }
    if zone == end {
        return (!trailing).then_some((clock, micros, None));
    }
    if bytes[zone] == b'Z' {
        return (zone + 1 == end).then_some((clock, micros, Some(TimeDelta::zero())));
    }
    let (offset, offset_micros, trailing) = clock_fields(bytes, zone + 1, end)?;
    if trailing {
        return None;
    }
    let magnitude = TimeDelta::seconds(i64::from(offset[0] * 3600 + offset[1] * 60 + offset[2]))
        + TimeDelta::microseconds(i64::from(offset_micros));
    let offset = if bytes[zone] == b'-' {
        -magnitude
    } else {
        magnitude
    };
    (offset.abs() < TimeDelta::hours(24)).then_some((clock, micros, Some(offset)))
}

/// CPython's `parse_hh_mm_ss_ff`: `HH[:?MM[:?SS[{.,}f+]]]` before `end`, and whether text
/// follows it.
fn clock_fields(bytes: &[u8], start: usize, end: usize) -> Option<([u32; 3], u32, bool)> {
    let mut clock = [0_u32; 3];
    let mut position = start;
    let mut separated = true;
    for (index, field) in clock.iter_mut().enumerate() {
        *field = digits(bytes, position, 2)?;
        let next = at(bytes, position + 2);
        position += 3;
        if index == 0 {
            separated = next == b':';
        }
        if position >= end {
            return Some((clock, 0, next != 0));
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
        position -= 1;
    }
    let count = (end - position).min(6);
    if count == 0 {
        return None;
    }
    let micros = digits(bytes, position, count)? * 10_u32.pow(6 - u32::try_from(count).ok()?);
    position += count;
    while at(bytes, position).is_ascii_digit() {
        position += 1;
    }
    Some((clock, micros, at(bytes, position) != 0))
}

/// `now` as Python's `datetime` holds it, to the microsecond.
pub(super) fn microseconds(moment: DateTime<Utc>) -> DateTime<Utc> {
    moment
        .with_nanosecond(moment.nanosecond() / 1_000 * 1_000)
        .unwrap_or(moment)
}

/// Python's `isoformat()` of an aware UTC time.
pub(super) fn isoformat(moment: DateTime<Utc>) -> String {
    let micros = moment.nanosecond() / 1_000;
    let fraction = if micros == 0 {
        String::new()
    } else {
        format!(".{micros:06}")
    };
    format!("{}{fraction}+00:00", moment.format("%Y-%m-%dT%H:%M:%S"))
}
