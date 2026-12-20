//! Row deltas and masked values of the v3 recordings (`tests/contracts/normalizers_v3.py`).
//!
//! A recording's `db_delta` entry names a table, its key and the compared columns, and holds the
//! rows Python added, removed and changed. `snapshot` reads those columns of the whole table,
//! `native_delta` subtracts two snapshots, and `Unit` compares the result with the recorded rows.
//! One `Unit` is one normalization unit: a placeholder means the same value throughout it and
//! nothing outside it. Rows are compared as sets, so a table's recorded row order is not checked.
//!
//! A comparison collects its differences and goes on, so a known one hides no other: a case
//! whose answer differs still shows which rows and frames it wrote.
//!
//! Included by path from the targets that replay recordings, not from `support/mod.rs`, which
//! every target compiles.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Map, Value, json};
use tokio_postgres::Client;

/// How far a ranked timestamp may lie from the test's clock. The recorder admits only instants
/// inside its run window; the hub's clock and this process's may differ a little.
const WINDOW: TimeDelta = TimeDelta::minutes(5);

pub type Rows = BTreeMap<String, Value>;

/// The placeholders bound so far in one normalization unit.
#[derive(Default)]
pub struct Unit {
    uuids: BTreeMap<u64, String>,
    times: Vec<(u64, DateTime<Utc>)>,
    sequences: Vec<(u64, i64)>,
    /// The UTC offset Python writes in this answer's times. The hub writes a row's times, so a
    /// row's unit has none.
    offset: Option<&'static str>,
    differences: Vec<String>,
}

/// Python's text for `time`: six fractional digits, or none for a whole second.
fn python_time(time: DateTime<Utc>, offset: &str) -> String {
    let text = time.format(if time.timestamp_subsec_micros() == 0 {
        "%Y-%m-%dT%H:%M:%S"
    } else {
        "%Y-%m-%dT%H:%M:%S%.6f"
    });
    format!("{text}{offset}")
}

/// `N` of a `@<kind>:N@` placeholder.
fn ordinal(text: &str, kind: &str) -> Option<u64> {
    text.strip_prefix('@')?
        .strip_prefix(kind)?
        .strip_prefix(':')?
        .strip_suffix('@')?
        .parse()
        .ok()
}

impl Unit {
    /// The unit of an answer whose times Python writes with `offset`: `+00:00` from
    /// `isoformat()`, `Z` where FastAPI encodes a `datetime`.
    pub fn answer(offset: &'static str) -> Self {
        Self {
            offset: Some(offset),
            ..Self::default()
        }
    }

    /// Compares `actual` with `recorded`, binding each placeholder it meets.
    pub fn compare(&mut self, at: &str, recorded: &Value, actual: &Value) {
        match (recorded, actual) {
            (Value::Object(wanted), Value::Object(found)) => {
                let names = |map: &Map<String, Value>| {
                    let mut names: Vec<String> = map.keys().cloned().collect();
                    names.sort();
                    names
                };
                if names(wanted) != names(found) {
                    self.differences.push(format!(
                        "{at}: fields {:?}, recorded {:?}: {actual}",
                        names(found),
                        names(wanted)
                    ));
                }
                for (name, value) in wanted {
                    if let Some(item) = found.get(name) {
                        self.compare(&format!("{at}/{name}"), value, item);
                    }
                }
            }
            (Value::Array(wanted), Value::Array(found)) => {
                if wanted.len() != found.len() {
                    self.differences.push(format!(
                        "{at}: {} items, recorded {}: {actual}",
                        found.len(),
                        wanted.len()
                    ));
                    return;
                }
                for (index, (value, item)) in wanted.iter().zip(found).enumerate() {
                    self.compare(&format!("{at}/{index}"), value, item);
                }
            }
            (Value::String(text), _) => {
                if let Err(error) = self.scalar(at, text, actual) {
                    self.differences.push(format!("{error:#}"));
                }
            }
            _ => {
                if recorded != actual {
                    self.differences
                        .push(format!("{at}: {actual}, recorded {recorded}"));
                }
            }
        }
    }

    fn scalar(&mut self, at: &str, recorded: &str, actual: &Value) -> Result<()> {
        if let Some(number) = ordinal(recorded, "uuid") {
            let id = actual.as_str().with_context(|| format!("{at}: {actual}"))?;
            let canonical = uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id);
            ensure!(canonical, "{at}: {id} is not a canonical UUID");
            let bound = self.uuids.entry(number).or_insert_with(|| id.to_owned());
            ensure!(bound == id, "{at}: {recorded} is {bound} and {id}");
        } else if let Some(rank) = ordinal(recorded, "ts") {
            let text = actual.as_str().with_context(|| format!("{at}: {actual}"))?;
            let time = DateTime::parse_from_rfc3339(text).with_context(|| at.to_owned())?;
            let time = time.with_timezone(&Utc);
            self.times.push((rank, time));
            ensure!(
                (Utc::now() - time).abs() < WINDOW,
                "{at}: {text} was not written by this run"
            );
            if let Some(offset) = self.offset {
                let python = python_time(time, offset);
                ensure!(text == python, "{at}: {text}, Python writes {python}");
            }
        } else if let Some(rank) = ordinal(recorded, "seq") {
            let number = actual.as_i64().with_context(|| format!("{at}: {actual}"))?;
            self.sequences.push((rank, number));
        } else {
            ensure!(
                actual == recorded,
                "{at}: {actual:.400}, recorded {recorded:.400}"
            );
        }
        Ok(())
    }

    /// Checks what one value alone cannot show: distinct ids, and times and numbers that compare
    /// as their recorded ranks do, ties included. Adds every difference of the unit to
    /// `differences` and answers the ids the recording masks.
    pub fn finish(self, at: &str, differences: &mut Vec<String>) -> BTreeMap<u64, String> {
        differences.extend(self.differences);
        let ids: BTreeSet<&String> = self.uuids.values().collect();
        if ids.len() != self.uuids.len() {
            differences.push(format!(
                "{at}: one id stands for two recorded ids: {:?}",
                self.uuids
            ));
        }
        if !ranked(&self.times) {
            differences.push(format!(
                "{at}: times do not compare as recorded: {:?}",
                self.times
            ));
        }
        if !ranked(&self.sequences) {
            differences.push(format!(
                "{at}: numbers do not compare as recorded: {:?}",
                self.sequences
            ));
        }
        self.uuids
    }
}

fn ranked<T: Ord>(values: &[(u64, T)]) -> bool {
    values.iter().all(|(rank, value)| {
        values
            .iter()
            .all(|(other_rank, other)| rank.cmp(other_rank) == value.cmp(other))
    })
}

fn names(list: &Value) -> Vec<&str> {
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

/// The compared columns of every row of the entry's table, by key.
pub async fn snapshot(client: &Client, entry: &Value) -> Result<Rows> {
    let table = entry["table"].as_str().context("delta table")?;
    let columns = names(&entry["columns"]);
    let key = names(&entry["key"]);
    ensure!(
        !key.is_empty() && key.iter().all(|column| columns.contains(column)),
        "{table}: the recorded key is not among its columns"
    );
    let object: Vec<String> = columns.iter().map(|c| format!("'{c}', {c}")).collect();
    let rows: Value = client
        .query_one(
            &format!(
                "SELECT COALESCE(jsonb_agg(jsonb_build_object({})), '[]'::jsonb) FROM {table}",
                object.join(", ")
            ),
            &[],
        )
        .await?
        .get(0);
    let mut keyed = Rows::new();
    for row in rows.as_array().context("rows")? {
        let id: Map<String, Value> = key
            .iter()
            .map(|column| ((*column).to_owned(), row[*column].clone()))
            .collect();
        let twin = keyed.insert(Value::Object(id).to_string(), row.clone());
        ensure!(twin.is_none(), "{table}: two rows share a key");
    }
    Ok(keyed)
}

fn native_delta(entry: &Value, before: &Rows, after: &Rows) -> Result<[Vec<Value>; 3]> {
    let missing_from = |rows: &Rows, other: &Rows| -> Vec<Value> {
        rows.iter()
            .filter(|(key, _)| !other.contains_key(*key))
            .map(|(_, row)| row.clone())
            .collect()
    };
    let mut changed = Vec::new();
    for (key, old) in before {
        let Some(new) = after.get(key) else { continue };
        for column in names(&entry["columns"]) {
            if old[column] != new[column] {
                changed.push(json!({
                    "key": serde_json::from_str::<Value>(key)?,
                    "column": column,
                    "before": old[column],
                    "after": new[column],
                }));
            }
        }
    }
    Ok([
        missing_from(after, before),
        missing_from(before, after),
        changed,
    ])
}

/// A row's sort text with its normalized columns blanked, so masked and real rows sort alike.
fn sort_text(entry: &Value, row: &Value) -> String {
    let masked = |column: &str| !entry["normalizers"][column].is_null();
    let blank = |fields: &Value| -> BTreeMap<String, Value> {
        fields
            .as_object()
            .into_iter()
            .flatten()
            .map(|(name, value)| {
                let value = if masked(name) {
                    Value::Null
                } else {
                    value.clone()
                };
                (name.clone(), value)
            })
            .collect()
    };
    // A changed-column entry is identified by its row's key and its column.
    match row.get("key") {
        Some(key) if key.is_object() => format!("{:?} {}", blank(key), row["column"]),
        _ => format!("{:?}", blank(row)),
    }
}

/// Holds the rows written between the two snapshots to the recorded ones and answers the ids the
/// recording masks.
pub fn compare_delta(
    entry: &Value,
    before: &Rows,
    after: &Rows,
    differences: &mut Vec<String>,
) -> Result<BTreeMap<u64, String>> {
    let table = entry["table"].as_str().unwrap_or_default();
    let mut unit = Unit::default();
    let native = native_delta(entry, before, after)?;
    for (kind, mut found) in ["added", "removed", "changed"].into_iter().zip(native) {
        let at = format!("{table} {kind}");
        let mut wanted = entry["recorded"][kind]
            .as_array()
            .with_context(|| format!("{at} is not recorded"))?
            .clone();
        wanted.sort_by_cached_key(|row| sort_text(entry, row));
        found.sort_by_cached_key(|row| sort_text(entry, row));
        unit.compare(&at, &Value::Array(wanted), &Value::Array(found));
    }
    Ok(unit.finish(table, differences))
}

/// Fails with every difference of every case, one to a line. `cases` pairs each replayed case
/// with its differences.
pub fn report(cases: &[(&str, Vec<String>)]) -> Result<()> {
    let differing = cases.iter().filter(|(_, found)| !found.is_empty()).count();
    let lines: Vec<String> = cases
        .iter()
        // Two recordings carry a megabyte of text, so a line is cut short.
        .flat_map(|(name, found)| {
            found
                .iter()
                .map(move |text| format!("{name}: {text:.2000}"))
        })
        .collect();
    ensure!(
        lines.is_empty(),
        "{differing} of {} recordings differ:\n{}",
        cases.len(),
        lines.join("\n")
    );
    Ok(())
}
