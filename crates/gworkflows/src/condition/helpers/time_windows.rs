use chrono::{DateTime, Datelike, Timelike, Utc, Weekday};
use chrono_tz::Tz;

use super::{Args, HelperError, Value, bind_with, text};
use crate::condition::value::decimal;

pub(crate) fn time_in_windows(
    args: &Args,
    rule_now: impl FnOnce() -> Result<DateTime<Utc>, HelperError>,
) -> Result<Value, HelperError> {
    if args.positional.len() > 1 {
        return Err(HelperError::Exception);
    }
    let [windows, now] = bind_with(args, &["windows", "now"], 1)?;
    // Rule expressions cannot supply a datetime. An explicit None uses the host clock.
    if !matches!(now, Value::None) {
        return Err(HelperError::Exception);
    }
    let windows = nonempty_sequence(&windows)?
        .iter()
        .map(Window::parse)
        .collect::<Result<Vec<_>, _>>()?;
    let now = rule_now()?;
    Ok(Value::Bool(
        windows.iter().any(|window| window.contains(now)),
    ))
}

struct Window {
    zone: Tz,
    start: u32,
    end: u32,
    days: Option<Vec<Weekday>>,
}

impl Window {
    fn parse(value: &Value) -> Result<Self, HelperError> {
        let Value::Dict(fields) = value else {
            return Err(HelperError::Exception);
        };
        let (mut zone, mut start, mut end, mut days) = (None, None, None, None);
        for (key, value) in fields.iter() {
            match text(key) {
                Some("tz") => {
                    zone = text(value).and_then(|name| name.parse().ok());
                }
                Some("start") => start = text(value).and_then(clock_minute),
                Some("end") => end = text(value).and_then(clock_minute),
                Some("days") => {
                    days = Some(
                        nonempty_sequence(value)?
                            .iter()
                            .map(weekday)
                            .collect::<Result<Vec<_>, _>>()?,
                    );
                }
                _ => return Err(HelperError::Exception),
            }
        }
        let (Some(zone), Some(start), Some(end)) = (zone, start, end) else {
            return Err(HelperError::Exception);
        };
        if start == end {
            return Err(HelperError::Exception);
        }
        Ok(Self {
            zone,
            start,
            end,
            days,
        })
    }

    fn contains(&self, now: DateTime<Utc>) -> bool {
        let local = now.with_timezone(&self.zone);
        let minute = local.hour() * 60 + local.minute();
        let today = local.weekday();
        let (inside, start_day) = if self.start < self.end {
            ((self.start..self.end).contains(&minute), today)
        } else if minute >= self.start {
            (true, today)
        } else {
            (minute < self.end, today.pred())
        };
        inside
            && self
                .days
                .as_ref()
                .is_none_or(|days| days.contains(&start_day))
    }
}

fn nonempty_sequence(value: &Value) -> Result<&[Value], HelperError> {
    match value {
        Value::List(items) | Value::Tuple(items) if !items.is_empty() => Ok(items),
        _ => Err(HelperError::Exception),
    }
}

fn weekday(value: &Value) -> Result<Weekday, HelperError> {
    match text(value) {
        Some("mon") => Ok(Weekday::Mon),
        Some("tue") => Ok(Weekday::Tue),
        Some("wed") => Ok(Weekday::Wed),
        Some("thu") => Ok(Weekday::Thu),
        Some("fri") => Ok(Weekday::Fri),
        Some("sat") => Ok(Weekday::Sat),
        Some("sun") => Ok(Weekday::Sun),
        _ => Err(HelperError::Exception),
    }
}

fn clock_minute(value: &str) -> Option<u32> {
    let mut chars = value.chars();
    let hour_tens = chars.next()?.to_digit(10)?;
    let hour_ones = chars.next()?;
    // Python's [01]\d|2[0-3] accepts Unicode decimal ones only in the first arm.
    let hour = match hour_tens {
        0 | 1 => hour_tens * 10 + decimal(hour_ones)?,
        2 if matches!(hour_ones, '0'..='3') => 20 + hour_ones.to_digit(10)?,
        _ => return None,
    };
    if chars.next()? != ':' {
        return None;
    }
    let minute_tens = chars.next()?.to_digit(10)?;
    let minute_ones = decimal(chars.next()?)?;
    if minute_tens > 5 || chars.next().is_some() {
        return None;
    }
    Some(hour * 60 + minute_tens * 10 + minute_ones)
}
