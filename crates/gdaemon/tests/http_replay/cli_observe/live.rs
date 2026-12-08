//! What a sealed CLI run against a named daemon is compared on: what the run itself did.
//!
//! - `db_delta`: each entry's table is read from the replay target's run database just before the
//!   child starts and again once it exits, as the Python recorder's `snapshot_table` reads it (the
//!   entry's columns in its order, sorted by its `order_by` or its key, each value in its JSON
//!   form), and the two snapshots go through `table_delta`. A run database that cannot be read
//!   fails the case, naming it and `db_delta`; the recorded rows are never echoed.
//! - `external_argv`: the calls the run's stubbed tools captured, aliased for the run and its
//!   account uid, kept only for the tools the side effect names, in call order.
//! - `cli_files_write`: each capture root (the sealed home or the case's cwd) must be the
//!   canonical directory it was when the run armed it, before the child starts and after it exits;
//!   one that is not fails the case, naming it and its capture root. Each entry is the one change
//!   list the same child's capture holds for its index; a missing, repeated or misplaced capture
//!   fails the case.
//!
//! A side effect on any other channel has no live capture on the sealed CLI path, so a live run of
//! a case that records one fails the case instead of answering it from its recording.

use std::path::Path;
use std::time::Duration;

use serde_json::{Map, Value};

use super::super::corpus::Case;
use super::super::db_delta::{Row, table_delta};
use super::super::normalize::Window;
use super::super::{DriverError, shape};

/// How long a snapshot waits to connect to the run database before failing the case.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The rows of every `db_delta` entry's table in the run database `database_url`, in entry order.
/// A case with no entry reads nothing.
pub(super) fn snapshot_tables(
    case: &Case,
    database_url: &str,
) -> Result<Vec<Vec<Row>>, DriverError> {
    if case.db_delta.is_empty() {
        return Ok(Vec::new());
    }
    let failed = |detail: String| {
        shape(format!(
            "{}: db_delta: the live snapshot of the run database failed: {detail}",
            case.name
        ))
    };
    // The synchronous client runs its own runtime, which cannot start inside the replay's.
    std::thread::scope(|scope| {
        scope
            .spawn(|| read_tables(&case.db_delta, database_url))
            .join()
            .map_err(|_| failed("the snapshot thread panicked".to_owned()))?
            .map_err(failed)
    })
}

fn read_tables(entries: &[Value], database_url: &str) -> Result<Vec<Vec<Row>>, String> {
    let mut config: postgres::Config = database_url
        .parse()
        .map_err(|error: postgres::Error| error.to_string())?;
    config.connect_timeout(CONNECT_TIMEOUT);
    let mut client = config
        .connect(postgres::NoTls)
        .map_err(|error| error.to_string())?;
    entries
        .iter()
        .map(|entry| read_table(&mut client, entry))
        .collect()
}

fn text_list(value: &Value, what: &str) -> Result<Vec<String>, String> {
    value
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .map(|item| item.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
        })
        .ok_or_else(|| format!("the entry's {what} is not a list of column names"))
}

fn quoted(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

/// One entry's table as the Python recorder's `snapshot_table` reads it.
fn read_table(client: &mut postgres::Client, entry: &Value) -> Result<Vec<Row>, String> {
    let table = entry["table"]
        .as_str()
        .ok_or_else(|| "a db_delta entry names no table".to_owned())?;
    let (schema, name) = match table.rsplit_once('.') {
        Some((schema, name)) => (Some(schema), name),
        None => (None, table),
    };
    let declared: Vec<(String, String)> = client
        .query(
            "SELECT column_name::text, data_type::text FROM information_schema.columns \
             WHERE table_schema::text = COALESCE($1::text, current_schema()::text) \
             AND table_name::text = $2::text ORDER BY ordinal_position",
            &[&schema, &name],
        )
        .map_err(|error| format!("{table}: {error}"))?
        .iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect::<Result<_, postgres::Error>>()
        .map_err(|error| format!("{table}: {error}"))?;
    if declared.is_empty() {
        return Err(format!("{table}: the run database has no such table"));
    }
    let columns = match &entry["columns"] {
        Value::String(all) if all == "all" => {
            declared.iter().map(|(name, _)| name.clone()).collect()
        }
        listed => text_list(listed, "columns")?,
    };
    let order_by = match entry.get("order_by") {
        Some(listed) if listed.as_array().is_some_and(|items| !items.is_empty()) => {
            text_list(listed, "order_by")?
        }
        _ => text_list(&entry["key"], "key")?,
    };
    let kinds: Vec<&str> = columns
        .iter()
        .map(|column| {
            declared
                .iter()
                .find(|(name, _)| name == column)
                .map(|(_, kind)| kind.as_str())
                .ok_or_else(|| format!("{table}: the run database's table has no column {column}"))
        })
        .collect::<Result<_, _>>()?;
    // A numeric value's JSON form is its text, as Python's is `str(Decimal)`.
    let selected: Vec<String> = columns
        .iter()
        .zip(&kinds)
        .map(|(column, kind)| {
            let cast = if *kind == "numeric" { "::text" } else { "" };
            format!("to_jsonb({}{cast})", quoted(column))
        })
        .collect();
    let relation = match schema {
        Some(schema) => format!("{}.{}", quoted(schema), quoted(name)),
        None => quoted(name),
    };
    let order: Vec<String> = order_by.iter().map(|column| quoted(column)).collect();
    let query = format!(
        "SELECT to_jsonb(ARRAY[{}]::jsonb[])::text FROM {relation} ORDER BY {}",
        selected.join(", "),
        order.join(", ")
    );
    client
        .query(query.as_str(), &[])
        .map_err(|error| format!("{table}: {error}"))?
        .iter()
        .map(|row| {
            let text: String = row
                .try_get(0)
                .map_err(|error| format!("{table}: {error}"))?;
            let values: Vec<Value> =
                serde_json::from_str(&text).map_err(|error| format!("{table}: {error}"))?;
            Ok(columns
                .iter()
                .zip(&kinds)
                .zip(values)
                .map(|((column, kind), value)| match value {
                    Value::String(text) if kind.starts_with("timestamp") => {
                        (column.clone(), Value::String(python_isoformat(&text)))
                    }
                    value => (column.clone(), value),
                })
                .collect::<Map<_, _>>())
        })
        .collect()
}

/// A PostgreSQL JSON timestamp in Python's `isoformat` form: a fractional second, when there is
/// one, padded to six digits, as Python always prints microseconds that are not zero.
fn python_isoformat(text: &str) -> String {
    let Some((whole, rest)) = text.split_once('.') else {
        return text.to_owned();
    };
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    let (fraction, offset) = rest.split_at(digits);
    format!("{whole}.{fraction:0<6}{offset}")
}

/// The observed `db_delta` of a live run: each entry's two snapshots through `table_delta`.
pub(super) fn db_delta(
    case: &Case,
    snapshots: &[(Vec<Row>, Vec<Row>)],
    window: &Window,
) -> Result<Vec<Value>, DriverError> {
    if snapshots.len() != case.db_delta.len() {
        return Err(shape(format!(
            "{}: db_delta: the live run read {} table snapshot(s) for {} entries",
            case.name,
            snapshots.len(),
            case.db_delta.len()
        )));
    }
    case.db_delta
        .iter()
        .zip(snapshots)
        .map(|(entry, (before, after))| {
            table_delta(before, after, entry, window).map_err(DriverError::Delta)
        })
        .collect()
}

/// The observed side effects of a live run, in the case's order: its external argv, kept for the
/// named tools, and each `cli_files_write` entry as the one capture `file_effects` holds for its
/// index (an empty change list included). A file capture that is missing, repeated, or names an
/// index that declares no `cli_files_write` entry is a shape error, as is a declared channel with
/// no live collector; nothing is answered from the recording.
pub(super) fn side_effects(
    case: &Case,
    external_argv: &[Value],
    file_effects: &[(usize, Value)],
) -> Result<Vec<Value>, DriverError> {
    let mut captured: Vec<Option<&Value>> = vec![None; case.side_effects.len()];
    for (index, observed) in file_effects {
        let declared = case
            .side_effects
            .get(*index)
            .is_some_and(|effect| effect["channel"] == "cli_files_write");
        if !declared {
            return Err(shape(format!(
                "{}: a live file capture names side effect {index}, which declares no \
                 cli_files_write entry",
                case.name
            )));
        }
        if captured[*index].replace(observed).is_some() {
            return Err(shape(format!(
                "{}: side effect {index} has more than one live cli_files_write capture",
                case.name
            )));
        }
    }
    case.side_effects
        .iter()
        .enumerate()
        .map(|(index, effect)| match effect["channel"].as_str() {
            Some("external_argv") => {
                let tools = &effect["match"]["tools"];
                let named = |call: &&Value| {
                    tools
                        .as_array()
                        .is_some_and(|tools| tools.contains(&call["tool"]))
                };
                Ok(Value::Array(
                    external_argv.iter().filter(named).cloned().collect(),
                ))
            }
            Some("cli_files_write") => captured[index].cloned().ok_or_else(|| {
                shape(format!(
                    "{}: side effect {index} declares cli_files_write, and the live run holds no \
                     capture for it",
                    case.name
                ))
            }),
            channel => Err(shape(format!(
                "{}: the sealed CLI replay has no live capture of the {channel:?} side effect",
                case.name
            ))),
        })
        .collect()
}

/// The capture roots of the case's `cli_files_write` side effects: the sealed home or its cwd.
pub(super) fn capture_roots<'a>(
    case: &Case,
    home: &'a Path,
    cwd: &'a Path,
) -> Result<Vec<(&'static str, &'a Path)>, DriverError> {
    case.side_effects
        .iter()
        .filter(|effect| effect["channel"] == "cli_files_write")
        .map(|effect| match effect["match"]["root"].as_str() {
            Some("home") => Ok(("home", home)),
            Some("cwd") => Ok(("cwd", cwd)),
            other => Err(shape(format!(
                "{}: a cli_files_write side effect names the capture root {other:?}, which is \
                 neither home nor cwd",
                case.name
            ))),
        })
        .collect()
}

/// Fail the case when a capture root is not a directory that is its own canonical path: a root
/// that is missing, or that is or passes through a symbolic link, is never followed or skipped.
pub(super) fn check_capture_roots(
    case: &Case,
    roots: &[(&str, &Path)],
    when: &str,
) -> Result<(), DriverError> {
    for (name, root) in roots {
        let canonical = root
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.is_dir())
            && root.canonicalize().is_ok_and(|resolved| resolved == *root);
        if !canonical {
            return Err(shape(format!(
                "{}: the cli_files_write capture root {name} is not the canonical directory the \
                 capture armed on {when}",
                case.name
            )));
        }
    }
    Ok(())
}
