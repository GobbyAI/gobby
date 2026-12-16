//! Seeds from the recorded v3 corpus (`tests/contracts/v3`): the startup channel rows the
//! manifest declares and the `db_delta` rows a recording captured, with the recording's
//! normalized placeholders (`@uuid:N@`, `@ts:N@`) resolved to fixed values, planted as
//! Python wrote them.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};
use tokio_postgres::Client;

fn v3_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts/v3")
}

fn load(name: &str) -> Result<Value> {
    let path = v3_dir().join(name);
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))
}

/// The channel rows the manifest's `family` startup block writes before the daemon starts,
/// in `comms_channels` columns (the manifest's `config` is the row's `config_json`).
pub fn startup_channels(family: &str) -> Result<Vec<Value>> {
    let manifest = load("manifest.json")?;
    let Some(channels) = manifest["startup"][family]["channels"].as_array() else {
        bail!("the manifest declares no {family} startup channels");
    };
    Ok(channels
        .iter()
        .map(|channel| {
            let mut row = Map::new();
            for column in ["id", "channel_type", "name", "enabled"] {
                row.insert(column.to_owned(), channel[column].clone());
            }
            row.insert("config_json".to_owned(), channel["config"].clone());
            Value::Object(row)
        })
        .collect())
}

/// `value` with each `@uuid:N@` replaced by a fixed uuid distinct per case and ordinal, and
/// each `@ts:N@` by `instants[N - 1]`.
fn resolve(value: &Value, case: u16, instants: &[&str]) -> Result<Value> {
    Ok(match value {
        Value::String(text) => match placeholder(text) {
            Some(("uuid", ordinal)) => {
                Value::String(format!("00000000-0000-4000-8000-{case:04x}{ordinal:08x}"))
            }
            Some(("ts", ordinal)) => {
                let Some(instant) = usize::try_from(ordinal)
                    .ok()
                    .and_then(|ordinal| ordinal.checked_sub(1))
                    .and_then(|index| instants.get(index))
                else {
                    bail!("no instant for {text}");
                };
                Value::String((*instant).to_owned())
            }
            Some(_) => bail!("an unresolvable placeholder {text}"),
            None => value.clone(),
        },
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| resolve(item, case, instants))
                .collect::<Result<_>>()?,
        ),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, item)| Ok((key.clone(), resolve(item, case, instants)?)))
                .collect::<Result<_>>()?,
        ),
        other => other.clone(),
    })
}

fn placeholder(text: &str) -> Option<(&str, u32)> {
    let inner = text.strip_prefix('@')?.strip_suffix('@')?;
    let (kind, ordinal) = inner.split_once(':')?;
    Some((kind, ordinal.parse().ok()?))
}

/// The rows the recorded case `name` added to `table`, resolved for case number `case`.
pub fn recorded_rows(name: &str, table: &str, case: u16, instants: &[&str]) -> Result<Vec<Value>> {
    let recording = load(&format!("{name}.json"))?;
    let Some(deltas) = recording["db_delta"].as_array() else {
        bail!("{name} records no db_delta");
    };
    let Some(delta) = deltas.iter().find(|delta| delta["table"] == table) else {
        bail!("{name} records no {table} delta");
    };
    let Some(added) = delta["recorded"]["added"].as_array() else {
        bail!("{name} records no added {table} rows");
    };
    added
        .iter()
        .map(|row| resolve(row, case, instants))
        .collect()
}

/// Insert `rows` into `table` naming only each row's columns, every value cast by the
/// column's own type, so the planted row is the captured one.
pub async fn plant(client: &Client, table: &str, rows: &[Value]) -> Result<()> {
    for row in rows {
        let Some(fields) = row.as_object() else {
            bail!("a {table} row is not an object");
        };
        let columns = fields.keys().cloned().collect::<Vec<_>>().join(", ");
        let statement = format!(
            "INSERT INTO {table} ({columns}) \
             SELECT {columns} FROM jsonb_populate_record(NULL::{table}, $1::jsonb)"
        );
        client
            .execute(&statement, &[row])
            .await
            .with_context(|| format!("plant a {table} row"))?;
    }
    Ok(())
}
