use chrono::{
    DateTime, Datelike, Days, LocalResult, Months, NaiveDateTime, Offset, TimeDelta, TimeZone,
    Timelike, Utc,
};
use chrono_tz::{GapInfo, Tz};
use croner::Cron;
use croner::parser::{CronParser, Seconds, Year};
use serde::{Deserialize, Serialize};

use crate::expression::normalize;

const MIN_INTERVAL_SECONDS: i64 = 60;
// The existing croniter search horizon, measured from the first candidate's year.
const SEARCH_YEARS: i32 = 50;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleType {
    Cron,
    Interval,
    Once,
}

pub struct ScheduleSpec<'a> {
    pub kind: ScheduleType,
    pub expression: Option<&'a str>,
    pub interval_seconds: Option<i64>,
    pub run_at: Option<DateTime<Utc>>,
    pub timezone: &'a str,
    pub enabled: bool,
}

/// Evaluate the job's next UTC instant using the same wall clock as Python.
pub fn compute_next_run(spec: &ScheduleSpec<'_>, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    if !spec.enabled {
        return None;
    }
    let zone = spec.timezone.parse::<Tz>().unwrap_or(Tz::UTC);
    let local_now = now.with_timezone(&zone);
    match spec.kind {
        ScheduleType::Cron => next_cron(spec.expression?, local_now),
        ScheduleType::Interval => {
            let interval = spec.interval_seconds.filter(|seconds| *seconds != 0)?;
            let delay = TimeDelta::try_seconds(interval.max(MIN_INTERVAL_SECONDS))?;
            resolve_wall(zone, local_now.naive_local().checked_add_signed(delay)?)
        }
        ScheduleType::Once => spec.run_at.filter(|run_at| *run_at > now),
    }
}

pub(crate) fn valid_cron_expression(expression: &str) -> bool {
    cron_fields(expression).is_some()
}

fn cron_fields(expression: &str) -> Option<([String; 7], i64)> {
    let expression = expression.trim();
    let alias = expression.to_ascii_lowercase();
    let expression = match alias.as_str() {
        "@hourly" => "0 * * * *",
        "@daily" | "@midnight" => "0 0 * * *",
        "@weekly" => "0 0 * * 0",
        "@monthly" => "0 0 1 * *",
        "@annually" | "@yearly" => "0 0 1 1 *",
        _ => expression,
    };

    // croniter puts seconds after DOW. Croner keeps seconds first.
    let fields: Vec<_> = expression.split_whitespace().collect();
    let (minute, hour, dom, month, dow, second, year, advance) = match *fields.as_slice() {
        [minute, hour, dom, month, dow] => (minute, hour, dom, month, dow, "0", "*", 60),
        [minute, hour, dom, month, dow, second] => (minute, hour, dom, month, dow, second, "*", 1),
        [minute, hour, dom, month, dow, second, year] => {
            (minute, hour, dom, month, dow, second, year, 1)
        }
        _ => return None,
    };
    let count = fields.len();
    Some((
        [
            normalize(minute, 0, count, "")?,
            normalize(hour, 1, count, "")?,
            normalize(dom, 2, count, dow)?,
            normalize(month, 3, count, "")?,
            normalize(dow, 4, count, dom)?,
            normalize(second, 5, count, "")?,
            normalize(year, 6, count, "")?,
        ],
        advance,
    ))
}

fn next_cron(expression: &str, now: DateTime<Tz>) -> Option<DateTime<Utc>> {
    let ([minute, hour, dom, month, dow, second, year], advance) = cron_fields(expression)?;

    let mut first = DateTime::from_timestamp(now.timestamp(), 0)?
        .checked_add_signed(TimeDelta::seconds(advance))?
        .with_timezone(&now.timezone())
        .naive_local();
    if advance == 60 {
        first = first.with_second(0)?;
    }

    let parser = CronParser::builder()
        .seconds(Seconds::Required)
        .year(Year::Required)
        .build();
    let parse = |expression: String| parser.parse(&expression).ok();
    let search = |dom: &str, dow: &str| {
        let wall = if dom == "*" {
            let cron = parse(format!("{second} {minute} {hour} * {month} {dow} {year}"))?;
            next_wall(&cron, first)?
        } else {
            let calendar = parse(format!("0 0 0 1 {month} * {year}"))?;
            let weekdays = parse(format!("0 0 0 * * {dow} *"))?;
            let clock = parse(format!("{second} {minute} {hour} * * * *"))?;
            next_wall_with_dom(first, dom, &calendar, &weekdays, &clock)?
        };
        if wall.year() - first.year() > SEARCH_YEARS {
            return None;
        }
        resolve_wall(now.timezone(), wall)
    };

    // Either of croniter's two day searches can exhaust its horizon. The
    // first retains qualified weekdays even when it clears the literal weekdays.
    let instant = if dom != "*" && dow != "*" {
        let first = if dow.contains(['#', 'L']) {
            search(&dom, &dow)?
        } else {
            search(&dom, "*")?
        };
        first.min(search("*", &dow)?)
    } else {
        search(&dom, &dow)?
    };
    adjust_across_dst(now, instant)
}

fn next_wall(cron: &Cron, first: NaiveDateTime) -> Option<NaiveDateTime> {
    cron.find_next_occurrence(&first.and_utc(), true)
        .ok()
        .map(|instant| instant.naive_utc())
}

fn next_wall_with_dom(
    first: NaiveDateTime,
    dom: &str,
    calendar: &Cron,
    weekdays: &Cron,
    clock: &Cron,
) -> Option<NaiveDateTime> {
    let days: Vec<u32> = dom.split(',').filter_map(|day| day.parse().ok()).collect();
    let last_day = dom.split(',').any(|day| day == "L");
    let mut cursor = first;
    while cursor.year() - first.year() <= SEARCH_YEARS {
        let date = cursor.date();
        let month = date.with_day(1)?.and_hms_opt(0, 0, 0)?;
        let allowed_month = next_wall(calendar, month)?;
        if allowed_month != month {
            cursor = allowed_month;
            continue;
        }
        let month_length = month
            .date()
            .checked_add_months(Months::new(1))?
            .pred_opt()?
            .day();
        let day = date.day();
        if !last_day || day != month_length {
            // croniter applies the day difference before it checks the month again.
            // In a short month, a selected 31 can carry past the first of next month.
            let mut selected = days.iter().copied().chain(last_day.then_some(month_length));
            let next_day = selected.find(|selected| *selected >= day);
            let next_day = next_day.or_else(|| days.first().map(|first| first + month_length))?;
            if next_day > day {
                cursor = date
                    .checked_add_days(Days::new(u64::from(next_day - day)))?
                    .and_hms_opt(0, 0, 0)?;
                continue;
            }
        }

        let midnight = date.and_hms_opt(0, 0, 0)?;
        let allowed_day = next_wall(weekdays, midnight)?;
        if allowed_day != midnight {
            cursor = allowed_day;
            continue;
        }
        let instant = next_wall(clock, cursor)?;
        if instant.date() == date {
            return Some(instant);
        }
        cursor = date.succ_opt()?.and_hms_opt(0, 0, 0)?;
    }
    None
}

fn resolve_wall(zone: Tz, wall: NaiveDateTime) -> Option<DateTime<Utc>> {
    match zone.from_local_datetime(&wall) {
        LocalResult::Single(instant) | LocalResult::Ambiguous(instant, _) => Some(instant.to_utc()),
        LocalResult::None => {
            // Python's zoneinfo uses the offset before a gap for its default fold.
            let (_, before) = GapInfo::new(&wall, &zone)?.begin?;
            wall.checked_sub_offset(before.fix())
                .map(|time| time.and_utc())
        }
    }
}

fn adjust_across_dst(now: DateTime<Tz>, instant: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let local = instant.with_timezone(&now.timezone());
    let offset_change = i64::from(local.offset().fix().local_minus_utc())
        - i64::from(now.offset().fix().local_minus_utc());
    let wall_elapsed = (local.naive_local() - now.naive_local()).abs();
    let before_midnight = TimeDelta::hours(i64::from(24 - now.hour()));
    let crossed_midnight = if offset_change > 0 {
        wall_elapsed >= before_midnight
    } else if offset_change < 0 {
        wall_elapsed + TimeDelta::seconds(offset_change.abs()) >= before_midnight
    } else {
        false
    };

    // croniter adjusts its wall time when the result spans the offset boundary.
    if crossed_midnight {
        let adjusted = local
            .naive_local()
            .checked_sub_signed(TimeDelta::seconds(offset_change))?;
        resolve_wall(now.timezone(), adjusted)
    } else {
        Some(instant)
    }
}

#[cfg(test)]
mod tests {
    use super::{ScheduleSpec, ScheduleType, compute_next_run, valid_cron_expression};
    use chrono::{DateTime, Utc};
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct DayOfWeekCorpus {
        now: DateTime<Utc>,
        cases: Vec<DayOfWeekCase>,
    }

    #[derive(Deserialize)]
    struct DayOfWeekCase {
        expression: String,
        valid: bool,
        next: Option<DateTime<Utc>>,
    }

    #[test]
    fn day_of_week_grammar_matches_croniter() -> anyhow::Result<()> {
        let corpus: DayOfWeekCorpus = serde_json::from_str(include_str!(
            "../../../tests/contracts/catalog/catalog_cron/day_of_week.json"
        ))?;
        assert!(!corpus.cases.is_empty());
        let mut mismatches = Vec::new();
        for case in corpus.cases {
            let spec = ScheduleSpec {
                kind: ScheduleType::Cron,
                expression: Some(&case.expression),
                interval_seconds: None,
                run_at: None,
                timezone: "UTC",
                enabled: true,
            };
            let actual = (
                valid_cron_expression(&case.expression),
                compute_next_run(&spec, corpus.now),
            );
            let expected = (case.valid, case.next);
            if actual != expected {
                mismatches.push(format!(
                    "{}: {actual:?}, expected {expected:?}",
                    case.expression
                ));
            }
        }
        assert!(mismatches.is_empty(), "\n{}", mismatches.join("\n"));
        Ok(())
    }
}
