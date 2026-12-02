use chrono::{DateTime, Utc};
use gobby_cron::schedule::{ScheduleSpec, ScheduleType, compute_next_run};
use serde::Deserialize;

#[derive(Deserialize)]
struct Corpus {
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    id: String,
    kwargs: Input,
    clock: Clock,
    expect: Expected,
}

#[derive(Deserialize)]
struct Input {
    schedule_type: ScheduleType,
    cron_expr: Option<String>,
    interval_seconds: Option<i64>,
    run_at: Option<DateTime<Utc>>,
    timezone: Option<String>,
    enabled: Option<bool>,
}

#[derive(Deserialize)]
struct Clock {
    instant: DateTime<Utc>,
}

#[derive(Deserialize)]
struct Expected {
    result: Option<DateTime<Utc>>,
}

fn check_recorded_cases(select: impl Fn(&str) -> bool) -> usize {
    let corpus: Corpus = serde_json::from_str(include_str!(
        "../../../tests/contracts/catalog/catalog_cron/schedules.json"
    ))
    .expect("read the recorded Cron schedule vectors");
    let mut checked = 0;
    for case in corpus.cases.into_iter().filter(|case| select(&case.id)) {
        let input = case.kwargs;
        let spec = ScheduleSpec {
            kind: input.schedule_type,
            expression: input.cron_expr.as_deref(),
            interval_seconds: input.interval_seconds,
            run_at: input.run_at,
            timezone: input.timezone.as_deref().unwrap_or("UTC"),
            enabled: input.enabled.unwrap_or(true),
        };
        assert_eq!(
            compute_next_run(&spec, case.clock.instant),
            case.expect.result,
            "{}",
            case.id
        );
        checked += 1;
    }
    checked
}

fn is_timezone_or_invalid_case(id: &str) -> bool {
    id.contains("_dst_") || id == "schedule_cron_minute_61" || id.starts_with("schedule_timezone_")
}

#[test]
fn recorded_schedules_match_at_fixed_instants() {
    let checked = check_recorded_cases(|id| !is_timezone_or_invalid_case(id));
    assert!(checked > 0, "selected recorded schedules");
}

#[test]
fn timezone_transitions_and_invalid_fields_match_python() {
    let now = "2027-01-15T10:20:30Z".parse().expect("fixed test instant");
    // Python cron_schedule.py:37-45 returns None for an absent or empty
    // expression and when croniter exhausts the search for a future match.
    for expression in [None, Some(""), Some("0 0 30 2 *")] {
        let spec = ScheduleSpec {
            kind: ScheduleType::Cron,
            expression,
            interval_seconds: None,
            run_at: None,
            timezone: "UTC",
            enabled: true,
        };
        assert_eq!(compute_next_run(&spec, now), None, "{expression:?}");
    }
    let checked = check_recorded_cases(is_timezone_or_invalid_case);
    assert!(checked > 0, "selected timezone and invalid schedule cases");
}

#[test]
fn croniter_ranges_and_extended_day_selectors_keep_their_meaning() {
    let now = "2027-01-15T10:20:30Z".parse().expect("fixed test instant");
    // Checked with Python croniter 6.0.0, pinned in uv.lock.
    let cases = [
        ("0 9 * * FRI-MON", Some("2027-01-16T09:00:00Z")),
        ("0 0 1 APR-JAN/3 *", Some("2027-04-01T00:00:00Z")),
        ("0 9 * * MON-MON", Some("2027-01-16T09:00:00Z")),
        ("0 0 * * L5", Some("2027-01-29T00:00:00Z")),
        ("0 0 0 * * 0", Some("2027-02-01T00:00:00Z")),
        ("0 0 1 1 * 0 2100", None),
        ("0 0 30 2 1", None),
        ("R(0-59)/1 9 * * *", Some("2027-01-16T09:00:00Z")),
        ("0 0 1 12/9 *", Some("2027-10-01T00:00:00Z")),
        ("0 0 1 12/2 *", Some("2027-03-01T00:00:00Z")),
        ("0 0 31/2 * *", Some("2027-01-17T00:00:00Z")),
        ("0 0 * * 6/8", Some("2027-01-17T00:00:00Z")),
        ("0 0 * * * 59/3", Some("2027-01-16T00:00:00Z")),
        ("0 0 L-3 * *", None),
        ("0 0 3-L * *", Some("2027-01-16T00:00:00Z")),
        ("0 0 13 * L5", None),
        ("0 0 20 * L1", None),
        ("0 0 13 * 1#4", None),
        ("0 0 26 * L5", Some("2027-01-29T00:00:00Z")),
        ("0 0 22 * 1#4", Some("2027-01-25T00:00:00Z")),
    ];
    for (expression, expected) in cases {
        let spec = ScheduleSpec {
            kind: ScheduleType::Cron,
            expression: Some(expression),
            interval_seconds: None,
            run_at: None,
            timezone: "UTC",
            enabled: true,
        };
        assert_eq!(
            compute_next_run(&spec, now),
            expected.map(|date| date.parse().expect("expected UTC instant")),
            "{expression}"
        );
    }
}

#[test]
fn overflowing_day_of_month_keeps_croniter_rollover() {
    let spec = ScheduleSpec {
        kind: ScheduleType::Cron,
        expression: Some("0 0 */15 * * *"),
        interval_seconds: None,
        run_at: None,
        timezone: "UTC",
        enabled: true,
    };
    let now = "2028-02-26T22:51:00Z".parse().expect("fixed test instant");
    let expected = "2028-03-16T00:00:00Z"
        .parse()
        .expect("croniter 6.0.0 result");
    assert_eq!(compute_next_run(&spec, now), Some(expected));
}
