//! Python 3.14's `datetime.fromisoformat` for a filter that requires a timezone
//! (`tasks/_listing.py:166-171`).

use chrono::{DateTime, Datelike, Days, NaiveDate, NaiveTime, TimeDelta, Utc, Weekday};

use crate::diff::python_repr;

/// The instant `text` names, or Python's `str(exc)`.
pub(super) fn aware(text: &str) -> Result<DateTime<Utc>, String> {
    parse(text).unwrap_or_else(|| Err(format!("Invalid isoformat string: {}", python_repr(text))))
}

/// `None` is text Python cannot parse; the inner error is a part out of range.
fn parse(text: &str) -> Option<Result<DateTime<Utc>, String>> {
    let split = separator(text.as_bytes())?;
    let day = day(text.as_bytes().get(..split)?)?;
    let Some(rest) = text.get(split..).filter(|rest| !rest.is_empty()) else {
        return Some(day.and(Err(NAIVE.to_owned())));
    };
    // The separator is any one character.
    let time = rest.get(rest.chars().next()?.len_utf8()..)?;
    let zone = time.find(['+', '-', 'Z']);
    let local = clock(
        time.get(..zone.unwrap_or(time.len()))?.as_bytes(),
        zone.is_none(),
    )?;
    let offset = match zone.map(|at| time.split_at(at).1) {
        None => None,
        Some("Z") => Some(TimeDelta::zero()),
        Some(zone) if zone.starts_with('Z') => return None,
        Some(zone) => {
            let offset = clock(&zone.as_bytes()[1..], true)?.elapsed();
            Some(if zone.starts_with('-') {
                -offset
            } else {
                offset
            })
        }
    };
    Some(instant(day, &local, offset))
}

const NAIVE: &str = "updated_since requires a timezone";

fn instant(
    day: Result<NaiveDate, String>,
    local: &Clock,
    offset: Option<TimeDelta>,
) -> Result<DateTime<Utc>, String> {
    if let Some(offset) = offset.filter(|offset| offset.abs() >= TimeDelta::days(1)) {
        return Err(format!(
            "offset must be a timedelta strictly between -timedelta(hours=24) and \
             timedelta(hours=24), not {}",
            timedelta_repr(offset)
        ));
    }
    let mut day = day?;
    let mut elapsed = local.elapsed();
    if local.hour == 24 {
        if elapsed != TimeDelta::days(1) {
            return Err("minute, second, and microsecond must be 0 when hour is 24".to_owned());
        }
        day = day
            .checked_add_days(Days::new(1))
            .filter(|day| day.year() <= 9999)
            .ok_or("year must be in 1..9999, not 10000")?;
        elapsed = TimeDelta::zero();
    } else if local.hour > 23 {
        return Err(format!("hour must be in 0..23, not {}", local.hour));
    }
    for (name, value) in [("minute", local.minute), ("second", local.second)] {
        if value > 59 {
            return Err(format!("{name} must be in 0..59, not {value}"));
        }
    }
    let offset = offset.ok_or(NAIVE)?;
    Ok(day.and_time(NaiveTime::MIN).and_utc() + elapsed - offset)
}

/// `repr()` of a `datetime.timedelta` of a day or more.
fn timedelta_repr(value: TimeDelta) -> String {
    let micros = value.num_microseconds().unwrap_or_default();
    let within = micros.rem_euclid(86_400_000_000);
    let mut parts = vec![format!("days={}", micros.div_euclid(86_400_000_000))];
    for (name, part) in [
        ("seconds", within / 1_000_000),
        ("microseconds", within % 1_000_000),
    ] {
        if part != 0 {
            parts.push(format!("{name}={part}"));
        }
    }
    format!("datetime.timedelta({})", parts.join(", "))
}

/// Where the date ends (`_find_isoformat_datetime_separator`).
fn separator(text: &[u8]) -> Option<usize> {
    if text.len() < 7 {
        return None;
    }
    let digit = |at: usize| text.get(at).is_some_and(u8::is_ascii_digit);
    Some(match (text[4], text[5]) {
        _ if text.len() == 7 => 7,
        (b'-', b'W') if text.get(8) != Some(&b'-') => 8,
        (b'-', b'W') if text.len() == 9 => return None,
        // `YYYY-Www-` then two digits is a week, a `-` separator and a time.
        (b'-', b'W') if digit(10) => 8,
        (b'-', _) => 10,
        (b'W', _) => {
            let end = (7..text.len()).find(|&at| !digit(at)).unwrap_or(text.len());
            match end {
                ..9 => end,
                _ if end % 2 == 0 => 7,
                _ => 8,
            }
        }
        _ => 8,
    })
}

/// The date `text` names, or Python's message for a part out of range.
fn day(text: &[u8]) -> Option<Result<NaiveDate, String>> {
    let mut at = 0;
    let year = digits(text, &mut at, 4)?;
    let separated = text.get(at) == Some(&b'-');
    at += usize::from(separated);
    let dash = |at: &mut usize| {
        let found = !separated || text.get(*at) == Some(&b'-');
        *at += usize::from(separated);
        found.then_some(())
    };
    let signed = i32::try_from(year).ok()?;
    if text.get(at) == Some(&b'W') {
        at += 1;
        let week = digits(text, &mut at, 2)?;
        let weekday = if at < text.len() {
            dash(&mut at)?;
            digits(text, &mut at, 1)?
        } else {
            1
        };
        let weekday = Weekday::try_from(u8::try_from(weekday.checked_sub(1)?).ok()?).ok()?;
        return (year > 0)
            .then(|| NaiveDate::from_isoywd_opt(signed, week, weekday))?
            .map(Ok);
    }
    let month = digits(text, &mut at, 2)?;
    dash(&mut at)?;
    let day = digits(text, &mut at, 2)?;
    Some(if year == 0 {
        Err("year must be in 1..9999, not 0".to_owned())
    } else if !(1..=12).contains(&month) {
        Err(format!("month must be in 1..12, not {month}"))
    } else {
        NaiveDate::from_ymd_opt(signed, month, day).ok_or_else(|| {
            let last = (28..=31)
                .rev()
                .find(|&day| NaiveDate::from_ymd_opt(signed, month, day).is_some())
                .unwrap_or(31);
            format!("day {day} must be in range 1..{last} for month {month} in year {year}")
        })
    })
}

struct Clock {
    hour: u32,
    minute: u32,
    second: u32,
    micro: u32,
}

impl Clock {
    fn elapsed(&self) -> TimeDelta {
        TimeDelta::seconds(i64::from(self.hour * 3600 + self.minute * 60 + self.second))
            + TimeDelta::microseconds(i64::from(self.micro))
    }
}

/// `parse_hh_mm_ss_ff`. Unless `whole`, Python ignores what is left after the last part it
/// reads, which a time before a timezone can carry.
fn clock(text: &[u8], whole: bool) -> Option<Clock> {
    let separated = text.get(2) == Some(&b':');
    let mut at = 0;
    let mut parts = [0; 4];
    for part in 0..3 {
        parts[part] = digits(text, &mut at, 2)?;
        let Some(&next) = text.get(at) else {
            break;
        };
        if at + 1 == text.len() {
            if whole {
                return None;
            }
            break;
        }
        match next {
            b'.' | b',' if part == 2 => {
                let fraction = &text[at + 1..];
                let read = fraction.len().min(6);
                parts[3] = digits(fraction, &mut 0, read)?
                    * 10_u32.pow(u32::try_from(6 - read).unwrap_or_default());
                if whole && !fraction.iter().all(u8::is_ascii_digit) {
                    return None;
                }
            }
            b':' if separated && part < 2 => at += 1,
            _ if !separated && part < 2 => {}
            _ => return None,
        }
    }
    let [hour, minute, second, micro] = parts;
    Some(Clock {
        hour,
        minute,
        second,
        micro,
    })
}

/// The `count` ASCII digits of `text` at `at`, which moves past them.
fn digits(text: &[u8], at: &mut usize, count: usize) -> Option<u32> {
    let part = text.get(*at..*at + count)?;
    *at += count;
    part.iter().try_fold(0, |value, byte| {
        byte.is_ascii_digit()
            .then(|| value * 10 + u32::from(byte - b'0'))
    })
}

#[cfg(test)]
mod tests {
    use super::aware;

    /// Python 3.14.3's answers: `astimezone(UTC).isoformat()`, or `str(exc)`.
    #[test]
    fn aware_matches_python() {
        let invalid = |text: &str| Err(format!("Invalid isoformat string: '{text}'"));
        let rows = [
            ("2026-12-03T10:11:12Z", Ok("2026-12-03T10:11:12+00:00")),
            (
                "2026-12-03 10:11:12.123456-06:00",
                Ok("2026-12-03T16:11:12.123456+00:00"),
            ),
            (
                "2026-12-03T10:11:12.1234567+05:30",
                Ok("2026-12-03T04:41:12.123456+00:00"),
            ),
            (
                "2026-12-03T10:11:12,5Z",
                Ok("2026-12-03T10:11:12.500+00:00"),
            ),
            ("2026-12-03T10Z", Ok("2026-12-03T10:00:00+00:00")),
            ("20261203T1011-0600", Ok("2026-12-03T16:11:00+00:00")),
            ("2026-W49-4T10:11:12Z", Ok("2026-12-03T10:11:12+00:00")),
            ("2026W494T10Z", Ok("2026-12-03T10:00:00+00:00")),
            ("2026W49T10Z", Ok("2026-11-30T10:00:00+00:00")),
            ("2026-W49T10Z", Ok("2026-11-30T10:00:00+00:00")),
            ("2026-12-03é10:11:12Z", Ok("2026-12-03T10:11:12+00:00")),
            ("2026-12-03T24:00:00Z", Ok("2026-12-04T00:00:00+00:00")),
            ("2026-12-03T10:11:12.Z", Ok("2026-12-03T10:11:12+00:00")),
            (
                "2026-12-03T10:11:12+01:02:03.000004",
                Ok("2026-12-03T09:09:08.999996+00:00"),
            ),
            ("2026-12-03T10:11:12+05:60", Ok("2026-12-03T04:11:12+00:00")),
            (
                "2026-12-03T24:00:01Z",
                Err("minute, second, and microsecond must be 0 when hour is 24"),
            ),
            (
                "2026-12-03T10:11:12",
                Err("updated_since requires a timezone"),
            ),
            ("2026-12-03", Err("updated_since requires a timezone")),
            ("2026W49", Err("updated_since requires a timezone")),
            (
                "2026-12-03T10:11:12+24:00",
                Err(
                    "offset must be a timedelta strictly between -timedelta(hours=24) and \
                     timedelta(hours=24), not datetime.timedelta(days=1)",
                ),
            ),
            (
                "2026-13-03T10:11:12Z",
                Err("month must be in 1..12, not 13"),
            ),
            (
                "2026-02-30T10:11:12Z",
                Err("day 30 must be in range 1..28 for month 2 in year 2026"),
            ),
            (
                "0000-01-03T10:11:12Z",
                Err("year must be in 1..9999, not 0"),
            ),
            ("2026-12-03T25:11:12Z", Err("hour must be in 0..23, not 25")),
            (
                "2026-12-03T10:61:12Z",
                Err("minute must be in 0..59, not 61"),
            ),
            (
                "2026-12-03T10:11:61Z",
                Err("second must be in 0..59, not 61"),
            ),
        ];
        for (text, wanted) in rows {
            let wanted = wanted.map(str::to_owned).map_err(str::to_owned);
            assert_eq!(aware(text).map(|at| at.to_rfc3339()), wanted, "{text}");
        }
        for text in [
            "2026-12-03T",
            "2026-12-03T10:1112Z",
            "2026-12-03T1011:12Z",
            "2026-12-03T10.5Z",
            "2026-12-03T10:11:12z",
            "2026-12-03T10:11:12Zx",
            "2026-12-03T10:11:12+",
            "2026-W54-1T10:11:12Z",
            "2026-W49-8T10:11:12Z",
            "2026-W49-0T10:11:12Z",
            "yesterday",
            "2026-1-3",
            " 2026-12-03T10:11:12Z",
        ] {
            assert_eq!(aware(text).map(|at| at.to_rfc3339()), invalid(text));
        }
    }
}
