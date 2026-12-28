use std::time::SystemTime;

use chrono::{DateTime, SecondsFormat, Utc};
use gobby_core::json::{CANONICAL, Json, PYTHON, dumps};
use serde_json::{Map, Value, json};

#[derive(Clone, Copy)]
pub(super) enum Section {
    InFlight,
    Closed,
    Escalated,
    Landings,
    Attention,
    Decisions,
    Stalled,
    Worktrees,
    IdleHolders,
}

impl Section {
    pub const ALL: [Self; 9] = [
        Self::InFlight,
        Self::Closed,
        Self::Escalated,
        Self::Landings,
        Self::Attention,
        Self::Decisions,
        Self::Stalled,
        Self::Worktrees,
        Self::IdleHolders,
    ];

    pub const fn key(self) -> &'static str {
        match self {
            Self::InFlight => "in_flight",
            Self::Closed => "closed",
            Self::Escalated => "escalated",
            Self::Landings => "landings",
            Self::Attention => "attention",
            Self::Decisions => "decisions",
            Self::Stalled => "stalled",
            Self::Worktrees => "worktrees",
            Self::IdleHolders => "idle_holders",
        }
    }
}

#[derive(Default)]
pub(super) struct ReportData {
    sections: [Vec<Value>; Section::ALL.len()],
    pub gaps: Vec<String>,
    pub load: Option<f64>,
    pub threshold: f64,
    pub removed: Vec<String>,
}

impl ReportData {
    pub const STALLED_SCOPE: &str = "stalled_project_scope_v1";

    pub fn with_load(load: Option<f64>, threshold: f64) -> Self {
        Self {
            load,
            threshold,
            ..Self::default()
        }
    }

    pub fn rows(&self, section: Section) -> &[Value] {
        &self.sections[section as usize]
    }

    pub fn push(&mut self, section: Section, row: Value) {
        self.sections[section as usize].push(row);
    }

    pub fn breaching_load(&self) -> Option<f64> {
        self.load.filter(|load| *load > self.threshold)
    }

    pub fn snapshot(&self) -> anyhow::Result<Value> {
        let mut snapshot = Map::new();
        for section in Section::ALL {
            let mut rows = Map::new();
            for row in self.rows(section) {
                let body = row_snapshot(section, row)?;
                rows.insert(row_key(row, &body), Value::String(body));
            }
            snapshot.insert(section.key().into(), Value::Object(rows));
        }
        let gaps = self
            .gaps
            .iter()
            .map(|gap| (gap.clone(), Value::String(gap.clone())))
            .collect();
        snapshot.insert("gaps".into(), Value::Object(gaps));
        let load = match self.breaching_load() {
            Some(load) => {
                let claim = dumps(&Json::from(&json!([load, self.threshold])), PYTHON).map_err(
                    |error| anyhow::anyhow!("cannot encode report load claim: {error:?}"),
                )?;
                json!({"load": claim})
            }
            None => json!({}),
        };
        snapshot.insert("load".into(), load);
        Ok(Value::Object(snapshot))
    }

    pub fn delta(&mut self, snapshot: &Value, baseline: &Value) -> anyhow::Result<()> {
        for section in Section::ALL {
            let key = section.key();
            let mut changed = Vec::new();
            for row in self.sections[section as usize].drain(..) {
                let encoded = row_snapshot(section, &row)?;
                let row = (row_key(&row, &encoded), row);
                if snapshot[key].get(&row.0) != baseline[key].get(&row.0) {
                    changed.push(row.1);
                }
            }
            self.sections[section as usize] = changed;
        }
        self.gaps.retain(|gap| baseline["gaps"].get(gap).is_none());
        if snapshot["load"].as_object().filter(|rows| !rows.is_empty())
            == baseline["load"].as_object().filter(|rows| !rows.is_empty())
        {
            self.load = None;
        }
        if let Some(sections) = baseline.as_object() {
            let scoped_stalls = sections
                .get(Self::STALLED_SCOPE)
                .and_then(Value::as_object)
                .is_some_and(Map::is_empty);
            for (key, rows) in sections {
                // Older snapshots cannot establish the project of a removed stalled seat.
                if key == Section::Stalled.key() && !scoped_stalls {
                    continue;
                }
                if let Some(rows) = rows.as_object() {
                    for row in rows.keys().filter(|row| snapshot[key].get(*row).is_none()) {
                        self.removed
                            .push(format!("{}: {row}", key.replace('_', " ")));
                    }
                }
            }
        }
        Ok(())
    }
}

pub(super) fn utc_iso(time: SystemTime) -> String {
    let utc = DateTime::<Utc>::from(time);
    let resolution = if utc.timestamp_subsec_micros() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    utc.to_rfc3339_opts(resolution, false)
}

fn row_snapshot(section: Section, row: &Value) -> anyhow::Result<String> {
    let mut body = row.as_object().cloned().unwrap_or_default();
    body.remove("idle_seconds");
    if matches!(section, Section::Worktrees) {
        body.remove("change_at");
    }
    dumps(&Json::from(&Value::Object(body)), CANONICAL)
        .map_err(|error| anyhow::anyhow!("cannot encode report snapshot row: {error:?}"))
}

fn row_key(row: &Value, encoded: &str) -> String {
    let parts = [
        "seq",
        "task_seq",
        "branch",
        "session_id",
        "session_ref",
        "run_id",
        "commit_sha",
    ]
    .into_iter()
    .filter_map(|name| row.get(name))
    .filter(|value| !value.is_null())
    .map(|value| {
        value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_owned)
    })
    .collect::<Vec<_>>();
    if parts.is_empty() {
        encoded.to_owned()
    } else {
        parts.join(":")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::comms_activation::operator_reports::store::destination_key;

    #[test]
    fn snapshot_and_delta_preserve_the_python_keys_and_values() -> anyhow::Result<()> {
        let witness: Value = serde_json::from_str(include_str!(
            "../../../tests/comms_activation_attachments/operator_report_snapshot.json"
        ))?;
        let row_time = |s: &str| -> anyhow::Result<String> {
            Ok(utc_iso(DateTime::parse_from_rfc3339(s)?.into()))
        };
        let mut data = ReportData {
            load: Some(72.5),
            threshold: 60.0,
            ..ReportData::default()
        };
        data.push(
            Section::InFlight,
            json!({"seq": 42, "title": "Café 🧪", "stage": null,
            "evidence_at": null, "claimed_at": row_time("2026-12-01T07:08:09Z")?}),
        );
        data.push(
            Section::InFlight,
            json!({"seq": 43, "title": "Fractional claim", "stage": null,
            "evidence_at": null, "claimed_at": row_time("2026-12-01T07:08:09.123456Z")?}),
        );
        let snapshot = data.snapshot()?;
        assert_eq!(snapshot, witness["snapshot"]);
        assert_eq!(
            destination_key("canal-é 🧪", "700001"),
            witness["destination_key"]
        );
        data.delta(&snapshot, &witness["snapshot"])?;
        assert_eq!(
            json!(data.rows(Section::InFlight).len()),
            witness["changed_in_flight"]
        );
        assert_eq!(json!(data.removed), witness["removed"]);
        assert_eq!(json!(data.load), witness["unchanged_delta_load"]);
        Ok(())
    }
}
