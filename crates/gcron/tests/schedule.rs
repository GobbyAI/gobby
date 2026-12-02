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

fn assert_recorded_cases(select: impl Fn(&str) -> bool) {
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
    assert!(checked > 0, "selected Cron schedule cases");
}

fn is_timezone_or_invalid_case(id: &str) -> bool {
    id.contains("_dst_") || id == "schedule_cron_minute_61" || id.starts_with("schedule_timezone_")
}

#[test]
fn recorded_schedules_match_at_fixed_instants() {
    assert_recorded_cases(|id| !is_timezone_or_invalid_case(id));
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
    assert_recorded_cases(is_timezone_or_invalid_case);
}
