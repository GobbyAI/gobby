//! Read-only projections of the checkout ownership records written by Python.

use std::collections::{BTreeMap, BTreeSet};

use gobby_core::{postgres_pool, session_variables::decode_default_value};
use gobby_sessions::model::TERMINAL_OWNER_STATUSES;
use gobby_workflows::engine::observers::Read;
use gobby_workflows::engine::{
    ClaimedTaskCarriers, FactReads, ForeignPathOwner, OwnershipReadError, PathOwners,
};
use gobby_workflows::seams::NodeCheckoutBackend;
use serde_json::Value;
use tokio_postgres::{IsolationLevel, Row, Transaction};
use uuid::Uuid;

use super::{HookFactReads, ownership_unavailable};

const OWNER_KEYS: [&str; 8] = [
    "session_dirty_files",
    "session_dirty_file_checkouts",
    "claimed_tasks",
    "task_edited_file_checkouts",
    "task_live_edit_starts",
    "task_selection_history",
    "task_edited_checkout_times",
    "session_unclaimed_edits",
];

const LEDGERS: &str = "
    SELECT h.task, h.checkouts -> $1::text,
           v.variables -> 'task_edited_checkout_times' -> h.task -> $1::text
    FROM session_variables AS v
    CROSS JOIN LATERAL jsonb_each(
        CASE WHEN jsonb_typeof(v.variables -> 'task_edited_checkout_hashes') = 'object'
             THEN v.variables -> 'task_edited_checkout_hashes' ELSE '{}'::jsonb END
    ) AS h(task, checkouts)
    WHERE jsonb_typeof(h.checkouts -> $1::text) = 'object'";

/// The sessions on machine `$2` with a status in `$1`, except `$3`, and their variables
/// named in `$4`.
const LIVE_OWNERS: &str = "
    SELECT s.id, s.seq_num, s.project_id, p.name,
           (SELECT jsonb_object_agg(d.name, d.default_value ORDER BY d.project_id IS NOT NULL)
            FROM session_variable_defaults AS d
            WHERE d.deleted_at IS NULL AND d.enabled
              AND (d.project_id IS NULL OR d.project_id = s.project_id)
              AND d.name = ANY($4)) AS defaults,
           (SELECT jsonb_object_agg(key, value)
            FROM jsonb_each(CASE WHEN jsonb_typeof(v.variables) = 'object'
                 THEN v.variables ELSE '{}'::jsonb END)
            WHERE key = ANY($4)) AS variables
    FROM sessions AS s
    LEFT JOIN projects AS p ON p.id = s.project_id
    LEFT JOIN session_variables AS v ON v.session_id = s.id
    WHERE s.status = ANY($1) AND s.machine_id = $2
      AND s.id IS DISTINCT FROM $3::uuid
    ORDER BY s.seq_num";

#[cfg(test)]
#[path = "ownership_sql_tests.rs"]
mod tests;

impl<B: NodeCheckoutBackend + Send + 'static> HookFactReads<B> {
    pub(super) async fn read_live_path_owners(
        &self,
        root: &str,
        exclude_session_id: &str,
        paths: Option<&BTreeSet<String>>,
    ) -> Result<PathOwners, OwnershipReadError> {
        let machine = self
            .admitted_machine(&self.project.to_string())
            .ok_or_else(|| ownership_unavailable("checkout ownership machine is unavailable"))?;
        let root = self.ownership_root(root).await?;
        let excluded = exclude_session_id.parse::<Uuid>().ok();
        let (mut owners, ledgers) = tokio::time::timeout_at(self.deadline.into(), async {
            let mut client = self.pool.get().await.map_err(hub_unavailable)?;
            let txn = client
                .build_transaction()
                .isolation_level(IsolationLevel::RepeatableRead)
                .read_only(true)
                .start()
                .await
                .map_err(hub_unavailable)?;
            let rows = txn
                .query(
                    LIVE_OWNERS,
                    &[
                        &TERMINAL_OWNER_STATUSES.as_slice(),
                        &machine,
                        &excluded,
                        &OWNER_KEYS.as_slice(),
                    ],
                )
                .await
                .map_err(hub_unavailable)?;
            let owners = live_owners(&rows, &root, paths).map_err(hub_unavailable)?;
            let ledgers = read_ledgers(&txn, &root, !owners.is_empty()).await?;
            txn.commit().await.map_err(hub_unavailable)?;
            Ok::<_, OwnershipReadError>((owners, ledgers))
        })
        .await
        .map_err(hub_unavailable)??;
        let held = owners.keys().cloned().collect();
        for (path, task) in self.ledger_owners(&root, &held, ledgers).await {
            if let Some(holders) = owners.get_mut(&path) {
                for holder in holders {
                    holder.ledger_task_id = Some(task.clone());
                }
            }
        }
        Ok(owners)
    }

    pub(super) async fn read_claimed_task_carriers(
        &self,
        session_id: &str,
        root: &str,
        paths: &BTreeSet<String>,
    ) -> Result<ClaimedTaskCarriers, OwnershipReadError> {
        let session = session_id
            .parse::<Uuid>()
            .map_err(|_| ownership_unavailable("invalid ownership session"))?;
        let root = self.ownership_root(root).await?;
        let (task_ids, ledgers) = tokio::time::timeout_at(self.deadline.into(), async {
            let mut client = self.pool.get().await.map_err(hub_unavailable)?;
            let txn = client
                .build_transaction()
                .isolation_level(IsolationLevel::RepeatableRead)
                .read_only(true)
                .start()
                .await
                .map_err(hub_unavailable)?;
            let rows = txn
                .query(
                    "SELECT id FROM tasks WHERE claimed_by_session_id = $1",
                    &[&session],
                )
                .await
                .map_err(hub_unavailable)?;
            let task_ids = rows
                .iter()
                .map(|row| row.try_get::<_, Uuid>(0).map(|task| task.to_string()))
                .collect::<Result<BTreeSet<_>, _>>()
                .map_err(hub_unavailable)?;
            let ledgers =
                read_ledgers(&txn, &root, !task_ids.is_empty() && !paths.is_empty()).await?;
            txn.commit().await.map_err(hub_unavailable)?;
            Ok::<_, OwnershipReadError>((task_ids, ledgers))
        })
        .await
        .map_err(hub_unavailable)??;
        let paths = self
            .ledger_owners(&root, paths, ledgers)
            .await
            .into_iter()
            .filter_map(|(path, task)| task_ids.contains(&task).then_some(path))
            .collect();
        Ok(ClaimedTaskCarriers { task_ids, paths })
    }

    async fn ownership_root(&self, root: &str) -> Result<String, OwnershipReadError> {
        match self.checkout_root(root).await {
            Read::Available(root) => Ok(root),
            _ => Err(ownership_unavailable("ownership checkout is unavailable")),
        }
    }

    async fn ledger_owners(
        &self,
        root: &str,
        paths: &BTreeSet<String>,
        ledgers: Vec<Ledger>,
    ) -> BTreeMap<String, String> {
        let wanted = ledgers
            .iter()
            .flat_map(|ledger| ledger.hashes.keys())
            .filter(|path| paths.contains(*path))
            .cloned()
            .collect();
        let current = self
            .file_fingerprints(root, &wanted)
            .await
            .into_iter()
            .filter_map(|(path, digest)| match digest {
                Read::Available(digest) => Some((path, digest)),
                _ => None,
            })
            .collect();
        newest_owners(&ledgers, &current)
    }
}

/// The task with the newest record of each path's current content.
pub(crate) fn newest_owners(
    ledgers: &[Ledger],
    current: &BTreeMap<String, Option<String>>,
) -> BTreeMap<String, String> {
    let mut newest = BTreeMap::<String, (f64, &str)>::new();
    for ledger in ledgers {
        for (path, recorded) in &ledger.hashes {
            if current.get(path) == Some(recorded) {
                let candidate = (
                    ledger.times.get(path).copied().unwrap_or(0.0),
                    ledger.task.as_str(),
                );
                if newest.get(path).is_none_or(|winner| candidate > *winner) {
                    newest.insert(path.clone(), candidate);
                }
            }
        }
    }
    newest
        .into_iter()
        .map(|(path, (_, task))| (path, task.to_owned()))
        .collect()
}

/// The paths other live sessions on `machine` hold dirty under `root`, where they overlap
/// `paths`. Each answer is the holder's own path.
pub(crate) async fn live_held_paths(
    txn: &postgres_pool::Transaction<'_>,
    machine: Uuid,
    excluded: Uuid,
    root: &str,
    paths: &BTreeSet<String>,
) -> anyhow::Result<BTreeSet<String>> {
    let rows = txn
        .query(
            LIVE_OWNERS,
            &[
                &TERMINAL_OWNER_STATUSES.as_slice(),
                &machine,
                &excluded,
                &OWNER_KEYS.as_slice(),
            ],
        )
        .await?;
    Ok(live_owners(&rows, root, Some(paths))?.into_keys().collect())
}

/// Every task's recorded contents under `root`, competing and historical ones included.
pub(crate) async fn checkout_ledgers(
    txn: &postgres_pool::Transaction<'_>,
    root: &str,
) -> anyhow::Result<Vec<Ledger>> {
    Ok(parse_ledgers(&txn.query(LEDGERS, &[&root]).await?)?)
}

fn hub_unavailable(_: impl std::fmt::Display) -> OwnershipReadError {
    ownership_unavailable("checkout ownership hub read failed")
}

/// The contents one task recorded in a checkout.
pub(crate) struct Ledger {
    pub(crate) task: String,
    pub(crate) hashes: BTreeMap<String, Option<String>>,
    times: BTreeMap<String, f64>,
}

async fn read_ledgers(
    txn: &Transaction<'_>,
    root: &str,
    needed: bool,
) -> Result<Vec<Ledger>, OwnershipReadError> {
    if !needed {
        return Ok(Vec::new());
    }
    // Historical and released claims still compete for the contents of a path.
    let rows = txn
        .query(LEDGERS, &[&root])
        .await
        .map_err(hub_unavailable)?;
    parse_ledgers(&rows).map_err(hub_unavailable)
}

fn parse_ledgers(rows: &[Row]) -> Result<Vec<Ledger>, tokio_postgres::Error> {
    rows.iter()
        .map(|row| {
            let hashes: Value = row.try_get(1)?;
            let times: Option<Value> = row.try_get(2)?;
            Ok(Ledger {
                task: row.try_get(0)?,
                hashes: checkout_entries(&hashes)
                    .filter_map(|(name, value)| {
                        let digest = match value {
                            Value::Null => None,
                            Value::String(digest) => Some(digest.clone()),
                            _ => return None,
                        };
                        Some((normalize_path(name)?, digest))
                    })
                    .collect(),
                times: times.as_ref().into_iter().flat_map(edit_times).collect(),
            })
        })
        .collect()
}

fn live_owners(
    rows: &[Row],
    root: &str,
    paths: Option<&BTreeSet<String>>,
) -> Result<PathOwners, tokio_postgres::Error> {
    let mut owners = PathOwners::new();
    for row in rows {
        add_live_owner(row, root, paths, &mut owners)?;
    }
    Ok(owners)
}

fn add_live_owner(
    row: &Row,
    root: &str,
    paths: Option<&BTreeSet<String>>,
    owners: &mut PathOwners,
) -> Result<(), tokio_postgres::Error> {
    let defaults: Option<Value> = row.try_get("defaults")?;
    let stored: Option<Value> = row.try_get("variables")?;
    let mut variables: serde_json::Map<String, Value> = defaults
        .iter()
        .flat_map(entries)
        .map(|(name, value)| (name.to_owned(), decode_default_value(value.clone())))
        .collect();
    if let Some(Value::Object(stored)) = stored {
        variables.extend(stored);
    }
    let variables = Value::Object(variables);
    let mut held = dirty_paths(&variables, root);
    if let Some(paths) = paths {
        held.retain(|path| paths.iter().any(|other| overlaps(path, other)));
    }
    if held.is_empty() {
        return Ok(());
    }

    let session_id = row.try_get::<_, Uuid>("id")?.to_string();
    let seq: Option<i32> = row.try_get("seq_num")?;
    let project: Option<String> = row.try_get("name")?;
    let project_id: Option<Uuid> = row.try_get("project_id")?;
    let project = project
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .or_else(|| project_id.map(|id| id.to_string()))
        .unwrap_or_default();
    let session_ref = seq.map_or_else(|| session_id.clone(), |seq| format!("{project}#{seq}"));

    let claims = &variables["claimed_tasks"];
    let claim_epochs = claim_epochs(&variables["task_selection_history"]);
    let task_times = entries(&variables["task_edited_checkout_times"])
        .flat_map(|(_, checkouts)| edit_times(&checkouts[root]));
    let unclaimed_times = entries(&variables["session_unclaimed_edits"][root])
        .filter_map(|(path, record)| Some((path.to_owned(), number(&record["edited_at"])?)));
    let times: Vec<_> = task_times.chain(unclaimed_times).collect();
    let starts = &variables["task_live_edit_starts"];
    let files = &variables["task_edited_file_checkouts"];
    for path in held {
        let task = live_task(&path, root, claims, starts, files, &claim_epochs);
        let edited_at = times
            .iter()
            .filter(|(entry, _)| overlaps(entry, &path))
            .map(|(_, time)| *time)
            .reduce(f64::max);
        owners
            .entry(path.clone())
            .or_default()
            .push(ForeignPathOwner {
                path,
                session_ref: session_ref.clone(),
                task_ref: task.map_or_else(String::new, |task| {
                    let value = &claims[task];
                    value
                        .as_str()
                        .map_or_else(|| value.to_string(), str::to_owned)
                }),
                owner_session_id: session_id.clone(),
                owner_task_id: task.map(str::to_owned),
                ledger_task_id: None,
                edited_at,
            });
    }
    Ok(())
}

fn dirty_paths(variables: &Value, root: &str) -> BTreeSet<String> {
    let dirty = path_list(&variables["session_dirty_files"]);
    let checkouts = &variables["session_dirty_file_checkouts"];
    let visible: BTreeSet<_> = path_list(&checkouts[root]).collect();
    let elsewhere: BTreeSet<_> = entries(checkouts)
        .filter(|(checkout, _)| *checkout != root)
        .flat_map(|(_, paths)| path_list(paths))
        .collect();
    dirty
        .filter(|path| visible.contains(path) || !elsewhere.contains(path))
        .collect()
}

fn live_task<'a>(
    path: &str,
    root: &str,
    claims: &'a Value,
    starts: &Value,
    files: &Value,
    epochs: &BTreeMap<&str, i64>,
) -> Option<&'a str> {
    let interval = entries(claims)
        .flat_map(|(task, _)| {
            entries(&starts[task][root]).filter_map(move |(entry, at)| {
                let at = match at {
                    Value::Bool(flag) => f64::from(u8::from(*flag)),
                    _ => number(at)?,
                };
                covers(entry, path).then_some((at, epochs.get(task).copied().unwrap_or(0), task))
            })
        })
        .max_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    interval.map(|(_, _, task)| task).or_else(|| {
        entries(claims)
            .map(|(task, _)| task)
            .filter(|task| path_list(&files[*task][root]).any(|entry| entry == path))
            .min_by_key(|task| (task.len(), *task))
    })
}

fn claim_epochs(history: &Value) -> BTreeMap<&str, i64> {
    let mut epochs = BTreeMap::new();
    for event in history.as_array().into_iter().flatten() {
        let (Some(task), Some(text)) = (event["task_id"].as_str(), event["epoch"].as_str()) else {
            continue;
        };
        let at = chrono::DateTime::parse_from_rfc3339(text)
            .map(|at| at.timestamp_micros())
            .or_else(|_| {
                text.parse::<chrono::NaiveDateTime>()
                    .map(|at| at.and_utc().timestamp_micros())
            });
        if let Ok(at) = at {
            epochs
                .entry(task)
                .and_modify(|epoch: &mut i64| *epoch = (*epoch).max(at))
                .or_insert(at);
        }
    }
    epochs
}

fn edit_times(value: &Value) -> impl Iterator<Item = (String, f64)> {
    checkout_entries(value).filter_map(|(path, at)| Some((normalize_path(path)?, number(at)?)))
}

// JSONB emits keys in length and byte order. Preserve Python's last valid
// record if legacy aliases normalize to the same checkout-relative path.
fn checkout_entries(value: &Value) -> impl Iterator<Item = (&str, &Value)> {
    let mut ordered: Vec<_> = entries(value).collect();
    ordered.sort_unstable_by_key(|(key, _)| (key.len(), *key));
    ordered.into_iter()
}

fn number(value: &Value) -> Option<f64> {
    value.as_f64().filter(|value| value.is_finite())
}

fn entries(value: &Value) -> impl Iterator<Item = (&str, &Value)> {
    value
        .as_object()
        .into_iter()
        .flatten()
        .map(|(key, value)| (key.as_str(), value))
}

fn path_list(value: &Value) -> impl Iterator<Item = String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|path| normalize_path(path.as_str()?))
}

fn normalize_path(path: &str) -> Option<String> {
    let path = path.replace('\\', "/");
    if path.is_empty() || path.starts_with('/') {
        return None;
    }
    let mut components = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                components.pop()?;
            }
            _ => components.push(part),
        }
    }
    Some(if components.is_empty() {
        ".".to_owned()
    } else {
        components.join("/")
    })
}

fn covers(parent: &str, child: &str) -> bool {
    parent == "."
        || parent == child
        || child
            .strip_prefix(parent.trim_end_matches('/'))
            .is_some_and(|rest| rest.starts_with('/'))
}

fn overlaps(first: &str, second: &str) -> bool {
    covers(first, second) || covers(second, first)
}

impl<B: NodeCheckoutBackend + Send + 'static> HookFactReads<B> {
    pub(super) async fn read_calls_in_flight(
        &self,
        root: &str,
        current_execution_id: Option<&str>,
    ) -> Read<bool> {
        let available = async {
                let client = self.pool.get().await.ok()?;
                let rows = client
                    .query(
                        "SELECT call.entry FROM session_variables AS vars
                         CROSS JOIN LATERAL jsonb_each(CASE
                             WHEN jsonb_typeof(vars.variables -> 'worktree_shell_calls') = 'object'
                             THEN vars.variables -> 'worktree_shell_calls' ELSE '{}'::jsonb END
                         ) AS call(id, entry)
                         WHERE call.entry -> 'root' = to_jsonb($1::text)
                           AND ($2::text IS NULL OR (call.id <> $2 AND NOT starts_with(call.id, 'edit:' || $2 || ':')))",
                        &[&root, &current_execution_id],
                    )
                    .await
                    .ok()?;
                let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
                for row in rows {
                    let entry: Value = row.try_get(0).ok()?;
                    if entry["pending_receipt"] == true || entry["output_path"].is_string() {
                        return Some(true);
                    }
                    let started_at = match entry.get("started_at") {
                        None => Some(0.0),
                        Some(Value::Bool(flag)) => Some(f64::from(u8::from(*flag))),
                        Some(Value::String(text)) => text.trim().parse().ok(),
                        Some(value) => value.as_f64(),
                    }
                    .filter(|at| at.is_finite())?;
                    if now - started_at < 600.0 {
                        return Some(true);
                    }
                }
                Some(false)
            }.await;
        available.map_or(Read::Unavailable, Read::Available)
    }
}
