use chrono::{DateTime, Utc};
use serde::Deserialize;

#[derive(Clone, Copy, Deserialize)]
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

pub fn compute_next_run(_spec: &ScheduleSpec<'_>, _now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    None
}
