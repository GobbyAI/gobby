//! A hand-off recipient's adoption of its pre-claim edits (`adopt_unclaimed_edits`,
//! src/gobby/workflows/task_claim_state.py:824-870 at fa7fa2a83f).
//!
//! [`observe`] reads the recipient's candidate inputs before any lock. It asks the probe for
//! fingerprints only when the candidates lie in one root that equals the checkout trusted code
//! binds the recipient to ([`CheckoutProbe::recipient_checkout`]) and every candidate path
//! stays inside it; anything else is no observation. [`adopt`] runs under the transfer lock.
//! It rereads those inputs through the session-variable mutation and refuses
//! [`TransferRefusal::RecipientEditsChanged`] if any moved. With no observation, or an adopted
//! record whose `edited_at` Python could not convert or persist, it writes nothing, so the
//! shared claim body refuses the unadopted edits. Otherwise it attributes each root's
//! unchanged candidates to the task (`attribute_paths_to_task`, :720-800) and settles every
//! pending record.
//!
//! Fingerprints are snapshots: the recheck catches ledger drift, not a later change on disk,
//! which Python's adoption cannot see either. Roots and paths are compared as the ledger
//! stores them (`record_unclaimed_edits` normalized each root when it wrote it). Confinement
//! here is lexical; the probe owns containment at the actual read, symlinks included. Ledger
//! entries of a shape Python would raise on are skipped and left as stored. A non-finite
//! `edited_at` always refuses, although Python persists one that `max` happens to drop.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{SystemTime, UNIX_EPOCH};

use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_core::session_variables::mutate_in;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{CheckoutProbe, TransferError, TransferRefusal};
use crate::write::{WriteError, column};

const PENDING: &str = "session_unclaimed_edits";
const DIRTY: &str = "session_dirty_file_checkouts";
const LIVE_STARTS: &str = "task_live_edit_starts";
const LIVE_CHECKOUTS: &str = "task_edited_file_checkouts";
const HISTORY: &str = "task_edited_file_checkouts_history";
const HISTORY_STARTED: &str = "task_edited_file_checkouts_history_started_at";
/// The keys candidates come from.
const INPUTS: [&str; 3] = [PENDING, DIRTY, LIVE_STARTS];
/// The inputs and `TASK_EDIT_LEDGER_KEYS` (task_claim_state.py:708-717).
const KEYS: &[&str] = &[
    PENDING,
    DIRTY,
    "task_edited_files",
    "task_edited_file_times",
    "task_edited_checkout_times",
    "task_edited_checkout_hashes",
    LIVE_STARTS,
    LIVE_CHECKOUTS,
    HISTORY,
    HISTORY_STARTED,
];

/// One path's content as the checkout holds it now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fingerprint {
    /// The content hash of a regular file or a link target.
    Present(String),
    Absent,
    /// The path exists but its content could not be read.
    Unreadable,
}

/// One checkout's answer for a set of paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FingerprintRead {
    /// Per-path facts; a path left out counts as unreadable.
    Observed(BTreeMap<String, Fingerprint>),
    /// No observation at all: the checkout could not be inspected.
    Unavailable,
}

/// What the recipient's ledger held before any lock, with the probe's answers.
pub(super) struct Observed {
    inputs: Map<String, Value>,
    /// Each candidate root's answers; `None` when any candidate root went unobserved.
    current: Option<BTreeMap<String, BTreeMap<String, Fingerprint>>>,
}

/// One root's pending records that are still dirty and held by no other task's live
/// attribution, in ledger order.
type Candidates = Vec<(String, Vec<(String, Map<String, Value>)>)>;

/// Read the recipient's candidate inputs and fingerprint every candidate, before any lock.
pub(super) async fn observe(
    pool: &Pool,
    recipient: Option<Uuid>,
    task_id: &str,
    probe: Option<&dyn CheckoutProbe>,
) -> Result<Observed, WriteError> {
    let Some(recipient) = recipient else {
        return Ok(Observed {
            inputs: Map::new(),
            current: None,
        });
    };
    let inputs = pool
        .transaction(None, async |tx| read_inputs(tx, recipient).await)
        .await?;
    let chosen = candidates(&inputs, task_id);
    let current = match probe {
        _ if chosen.is_empty() => Some(BTreeMap::new()),
        Some(probe) => fingerprints(probe, &recipient.to_string(), chosen).await,
        None => None,
    };
    Ok(Observed { inputs, current })
}

/// The probe's answers for the one candidate root, asked only when that root is the checkout
/// trusted code binds `recipient` to and every candidate path is confined to it.
async fn fingerprints(
    probe: &dyn CheckoutProbe,
    recipient: &str,
    chosen: Candidates,
) -> Option<BTreeMap<String, BTreeMap<String, Fingerprint>>> {
    let [(root, records)] = <[_; 1]>::try_from(chosen).ok()?;
    let paths: BTreeSet<String> = records.into_iter().map(|(path, _)| path).collect();
    if !paths.iter().all(|path| confined(path)) {
        return None;
    }
    let bound = probe.recipient_checkout(recipient).await?;
    if !bound.starts_with('/') || bound != root {
        return None;
    }
    match probe.recipient_fingerprints(&root, &paths).await {
        FingerprintRead::Observed(answers) => Some(BTreeMap::from([(root, answers)])),
        FingerprintRead::Unavailable => None,
    }
}

/// A repo-relative path that names something inside its checkout: no NUL, and no empty, `.`
/// or `..` segment, which also refuses a leading `/`.
fn confined(path: &str) -> bool {
    !path.contains('\0')
        && path
            .split('/')
            .all(|segment| !matches!(segment, "" | "." | ".."))
}

/// Under the transfer lock: refuse drift since [`observe`], keep everything when a candidate
/// went unobserved, else adopt the unchanged candidates and settle the pending ledger.
pub(super) async fn adopt(
    tx: &Transaction<'_>,
    recipient: Uuid,
    task_id: &str,
    observed: &Observed,
) -> Result<(), TransferError> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64());
    let outcome = mutate_in(tx, recipient, KEYS, false, |variables| {
        if inputs(variables) != observed.inputs {
            return (Err(TransferRefusal::RecipientEditsChanged), false);
        }
        let adoptions = observed
            .current
            .as_ref()
            .and_then(|current| plan(variables, task_id, current));
        match adoptions {
            Some(adoptions) => (Ok(()), settle(variables, task_id, adoptions, now)),
            None => (Ok(()), false),
        }
    })
    .await
    .map_err(WriteError::from)?;
    Ok(outcome?)
}

async fn read_inputs(
    tx: &Transaction<'_>,
    recipient: Uuid,
) -> Result<Map<String, Value>, WriteError> {
    let row = tx
        .query_opt(
            "SELECT stored -> $2::text, stored -> $3::text, stored -> $4::text
             FROM (SELECT CASE WHEN jsonb_typeof(variables) = 'object' THEN variables
                   ELSE '{}'::jsonb END AS stored
                   FROM session_variables WHERE session_id = $1) AS session_state",
            &[&recipient, &INPUTS[0], &INPUTS[1], &INPUTS[2]],
        )
        .await?;
    let mut inputs = Map::new();
    if let Some(row) = row {
        for (index, key) in INPUTS.iter().enumerate() {
            if let Some(value) = column::<Option<Value>>(&row, index)? {
                inputs.insert((*key).to_owned(), value);
            }
        }
    }
    Ok(inputs)
}

/// The stored candidate inputs, as `mutate_in` presents present keys.
fn inputs(variables: &Map<String, Value>) -> Map<String, Value> {
    INPUTS
        .iter()
        .filter_map(|key| Some(((*key).to_owned(), variables.get(*key)?.clone())))
        .collect()
}

fn candidates(variables: &Map<String, Value>, task_id: &str) -> Candidates {
    let Some(Value::Object(pending)) = variables.get(PENDING) else {
        return Vec::new();
    };
    let dirty = object(variables.get(DIRTY));
    let live = object(variables.get(LIVE_STARTS));
    pending
        .iter()
        .filter_map(|(root, records)| {
            let Value::Object(records) = records else {
                return None;
            };
            let still_dirty = members(dirty.get(root));
            let held: BTreeSet<String> = live
                .iter()
                .filter(|(other, _)| *other != task_id)
                .filter_map(|(_, checkouts)| checkouts.as_object())
                .flat_map(|checkouts| members(checkouts.get(root)))
                .collect();
            let chosen: Vec<(String, Map<String, Value>)> = records
                .iter()
                .filter(|(path, _)| still_dirty.contains(*path) && !held.contains(*path))
                .filter_map(|(path, record)| Some((path.clone(), record.as_object()?.clone())))
                .collect();
            (!chosen.is_empty()).then(|| (root.clone(), chosen))
        })
        .collect()
}

/// One root's unchanged candidates, sorted, with the digests and stamp to attribute.
struct Adoption {
    root: String,
    paths: Vec<String>,
    digests: Map<String, Value>,
    stamp: f64,
}

/// Every root's adoption, or `None` when an adopted record's `edited_at` is one Python cannot
/// convert or persist: its adoption raises before any write.
fn plan(
    variables: &Map<String, Value>,
    task_id: &str,
    current: &BTreeMap<String, BTreeMap<String, Fingerprint>>,
) -> Option<Vec<Adoption>> {
    let mut adoptions = Vec::new();
    for (root, records) in candidates(variables, task_id) {
        let answers = current.get(&root);
        let adopted: BTreeMap<String, Map<String, Value>> = records
            .into_iter()
            .filter(|(path, record)| {
                unchanged(record, answers.and_then(|answers| answers.get(path)))
            })
            .collect();
        if adopted.is_empty() {
            continue;
        }
        let mut stamp = f64::NEG_INFINITY;
        for record in adopted.values() {
            stamp = stamp.max(edited_at(record)?);
        }
        let digests: Map<String, Value> = adopted
            .iter()
            .map(|(path, record)| {
                (
                    path.clone(),
                    record.get("digest").cloned().unwrap_or(Value::Null),
                )
            })
            .collect();
        adoptions.push(Adoption {
            root,
            paths: adopted.into_keys().collect(),
            digests,
            stamp,
        });
    }
    Some(adoptions)
}

/// Settle the pending ledger and attribute each adoption. Returns whether anything changed.
fn settle(
    variables: &mut Map<String, Value>,
    task_id: &str,
    adoptions: Vec<Adoption>,
    now: f64,
) -> bool {
    let previous = variables.insert(PENDING.to_owned(), Value::Null);
    let mut changed = previous != Some(Value::Null);
    for adoption in adoptions {
        let Adoption {
            root,
            paths,
            digests,
            stamp,
        } = adoption;
        attribute(variables, task_id, &paths, &root, digests, stamp, now);
        changed = true;
    }
    changed
}

/// `float(record.get("edited_at", 0.0))`, finite: `None` where Python raises, and where
/// `json.dumps` would write `NaN` or `Infinity`, which the jsonb cast rejects.
fn edited_at(record: &Map<String, Value>) -> Option<f64> {
    let stamp = match record.get("edited_at") {
        None => 0.0,
        Some(Value::Bool(flag)) => f64::from(u8::from(*flag)),
        Some(Value::Number(number)) => number.as_f64()?,
        Some(Value::String(text)) => python_float(text)?,
        Some(_) => return None,
    };
    stamp.is_finite().then_some(stamp)
}

/// Python's `float(str)` for decimal text: surrounding whitespace, and single `_` between
/// digits. Non-ASCII digits, which Python also reads, are refused.
fn python_float(text: &str) -> Option<f64> {
    let text = text.trim();
    let bytes = text.as_bytes();
    let grouped = bytes.iter().enumerate().all(|(index, byte)| {
        *byte != b'_'
            || (index > 0
                && bytes[index - 1].is_ascii_digit()
                && bytes.get(index + 1).is_some_and(u8::is_ascii_digit))
    });
    if !grouped {
        return None;
    }
    text.replace('_', "").parse().ok()
}

/// `current.get(path) == record.get("digest")`: an unreadable or unanswered path is `None`.
fn unchanged(record: &Map<String, Value>, now: Option<&Fingerprint>) -> bool {
    match (record.get("digest"), now) {
        (Some(Value::String(digest)), Some(Fingerprint::Present(hash))) => digest == hash,
        (None | Some(Value::Null), None | Some(Fingerprint::Absent | Fingerprint::Unreadable)) => {
            true
        }
        _ => false,
    }
}

/// `attribute_paths_to_task` with a checkout (task_claim_state.py:720-800); `paths` sorted.
fn attribute(
    variables: &mut Map<String, Value>,
    task_id: &str,
    paths: &[String],
    root: &str,
    digests: Map<String, Value>,
    stamp: f64,
    now: f64,
) {
    record_live_starts(variables, task_id, paths, root, stamp);
    transfer_live_checkout_paths(variables, task_id, paths, root);

    let mut files = object(variables.get("task_edited_files"));
    let stored = match files.get(task_id) {
        Some(Value::String(path)) if !path.is_empty() => vec![path.clone()],
        other => path_list(other),
    };
    files.insert(task_id.to_owned(), extended(stored, paths));
    variables.insert("task_edited_files".to_owned(), Value::Object(files));

    raise_times(
        variables,
        "task_edited_file_times",
        task_id,
        None,
        paths,
        stamp,
    );
    raise_times(
        variables,
        "task_edited_checkout_times",
        task_id,
        Some(root),
        paths,
        stamp,
    );

    // record_task_content_hashes (:684-699).
    let mut hashes = object(variables.get("task_edited_checkout_hashes"));
    let mut task_hashes = object(hashes.get(task_id));
    let mut root_hashes = object(task_hashes.get(root));
    root_hashes.extend(digests);
    task_hashes.insert(root.to_owned(), Value::Object(root_hashes));
    hashes.insert(task_id.to_owned(), Value::Object(task_hashes));
    variables.insert(
        "task_edited_checkout_hashes".to_owned(),
        Value::Object(hashes),
    );

    if !variables.contains_key(HISTORY_STARTED) {
        variables.insert(HISTORY_STARTED.to_owned(), Value::from(now));
    }
    for ledger in [LIVE_CHECKOUTS, HISTORY] {
        let mut checkouts = object(variables.get(ledger));
        let mut task_checkouts = object(checkouts.get(task_id));
        let stored = path_list(task_checkouts.get(root));
        task_checkouts.insert(root.to_owned(), extended(stored, paths));
        checkouts.insert(task_id.to_owned(), Value::Object(task_checkouts));
        variables.insert(ledger.to_owned(), Value::Object(checkouts));
    }
}

/// `record_task_live_edit_starts` (:469-477): keep each path's earliest stamp.
fn record_live_starts(
    variables: &mut Map<String, Value>,
    task_id: &str,
    paths: &[String],
    root: &str,
    stamp: f64,
) {
    let mut starts = object(variables.get(LIVE_STARTS));
    let mut task_starts = object(starts.get(task_id));
    let mut checkout = object(task_starts.get(root));
    for path in paths {
        let kept = checkout
            .get(path)
            .filter(|prior| prior.as_f64().is_some_and(|prior| prior <= stamp))
            .cloned();
        checkout.insert(path.clone(), kept.unwrap_or_else(|| Value::from(stamp)));
    }
    task_starts.insert(root.to_owned(), Value::Object(checkout));
    starts.insert(task_id.to_owned(), Value::Object(task_starts));
    variables.insert(LIVE_STARTS.to_owned(), Value::Object(starts));
}

/// `transfer_live_checkout_paths` (:497-524): every other task loses the paths in `root`
/// from its live checkout ledger and its live starts.
fn transfer_live_checkout_paths(
    variables: &mut Map<String, Value>,
    task_id: &str,
    paths: &[String],
    root: &str,
) {
    let moved = |value: &Value| {
        value
            .as_str()
            .is_some_and(|path| paths.iter().any(|p| p == path))
    };
    if let Some(Value::Object(live)) = variables.get_mut(LIVE_CHECKOUTS) {
        for (other, checkouts) in live.iter_mut() {
            if other == task_id {
                continue;
            }
            let Some(checkouts) = checkouts.as_object_mut() else {
                continue;
            };
            let Some(Value::Array(files)) = checkouts.get_mut(root) else {
                continue;
            };
            let before = files.len();
            files.retain(|path| !moved(path));
            if files.is_empty() && files.len() != before {
                checkouts.remove(root);
            }
        }
    }
    // release_task_live_edit_starts (:480-494) for each other task.
    if let Some(Value::Object(starts)) = variables.get_mut(LIVE_STARTS) {
        let others: Vec<String> = starts.keys().filter(|id| *id != task_id).cloned().collect();
        for other in others {
            let Some(Value::Object(checkouts)) = starts.get_mut(&other) else {
                continue;
            };
            if let Some(Value::Object(root_starts)) = checkouts.get_mut(root) {
                for path in paths {
                    root_starts.remove(path);
                }
                if root_starts.is_empty() {
                    checkouts.remove(root);
                }
            }
            if checkouts.is_empty() {
                starts.remove(&other);
            }
        }
    }
}

/// `max(previous, stamp)` per path under `[task_id]` (and `[root]`), or `stamp` when the
/// previous value is not a number.
fn raise_times(
    variables: &mut Map<String, Value>,
    key: &str,
    task_id: &str,
    root: Option<&str>,
    paths: &[String],
    stamp: f64,
) {
    let mut all = object(variables.get(key));
    let mut task_times = object(all.get(task_id));
    let mut times = match root {
        Some(root) => object(task_times.get(root)),
        None => task_times.clone(),
    };
    for path in paths {
        let raised = times
            .get(path)
            .and_then(Value::as_f64)
            .map_or(stamp, |previous| previous.max(stamp));
        times.insert(path.clone(), Value::from(raised));
    }
    match root {
        Some(root) => {
            task_times.insert(root.to_owned(), Value::Object(times));
        }
        None => task_times = times,
    }
    all.insert(task_id.to_owned(), Value::Object(task_times));
    variables.insert(key.to_owned(), Value::Object(all));
}

fn object(value: Option<&Value>) -> Map<String, Value> {
    match value {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    }
}

/// A path collection: an array's strings or an object's keys.
fn members(value: Option<&Value>) -> BTreeSet<String> {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect(),
        Some(Value::Object(map)) => map.keys().cloned().collect(),
        _ => BTreeSet::new(),
    }
}

/// A stored path list's non-empty strings, first occurrence kept.
fn path_list(value: Option<&Value>) -> Vec<String> {
    let mut list = Vec::new();
    if let Some(Value::Array(items)) = value {
        for path in items.iter().filter_map(Value::as_str) {
            if !path.is_empty() && !list.iter().any(|kept| kept == path) {
                list.push(path.to_owned());
            }
        }
    }
    list
}

fn extended(mut list: Vec<String>, paths: &[String]) -> Value {
    for path in paths {
        if !list.contains(path) {
            list.push(path.clone());
        }
    }
    Value::Array(list.into_iter().map(Value::String).collect())
}
