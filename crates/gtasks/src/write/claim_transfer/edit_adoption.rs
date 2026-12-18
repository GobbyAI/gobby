//! A claimant's adoption of its pre-claim edits (`adopt_unclaimed_edits`,
//! src/gobby/workflows/task_claim_state.py:824-870 at fa7fa2a83f): a hand-off's recipient, or
//! the session that `claim_task` or `create_task` claims for. Below, the recipient is any of them.
//!
//! [`observe`] reads the recipient's candidate inputs before any lock. It asks the probe for
//! fingerprints only when the candidates lie in one root that equals both the checkout the
//! recipient's stored rows select ([`CheckoutBinding`]) and the one trusted code binds it to
//! ([`CheckoutProbe::recipient_checkout`]), and every candidate path stays inside it; anything
//! else is no observation. [`adopt`] runs under the transfer lock. It rereads the binding's
//! rows, then those inputs through the session-variable mutation, and answers false if any
//! moved, which every caller refuses. With no observation, a ledger entry
//! of a shape Python's adoption raises on, or an adopted record whose `edited_at` Python could
//! not convert or persist, it writes nothing, so the shared claim body refuses the unadopted
//! edits. Otherwise it attributes each root's unchanged candidates to the task
//! (`attribute_paths_to_task`, :720-800) and settles every pending record.
//!
//! Fingerprints are snapshots: the recheck catches ledger and binding drift, not a later change
//! on disk, which Python's adoption cannot see either. Roots and paths are compared as the ledger
//! stores them (`record_unclaimed_edits` normalized each root when it wrote it). Confinement
//! here is lexical; the probe owns containment at the actual read, symlinks included. Two
//! refusals are deliberate differences: a non-finite `edited_at`, although Python persists one
//! that `max` happens to drop, and a truthy non-string prior path, which Python rewrites as
//! `str()` text (refusing keeps that attribution without imitating Python's repr).

use std::collections::{BTreeMap, BTreeSet};
use std::time::{SystemTime, UNIX_EPOCH};

use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_core::session_variables::mutate_in;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::CheckoutProbe;
use super::checkout_binding::CheckoutBinding;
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
pub(crate) struct Observed {
    inputs: Map<String, Value>,
    /// Each candidate root's answers; `None` when any candidate root went unobserved.
    current: Option<BTreeMap<String, BTreeMap<String, Fingerprint>>>,
    /// The binding that chose the checkout the probe read; `None` when it read nothing.
    binding: Option<CheckoutBinding>,
}

/// One root's pending records that are still dirty and held by no other task's live
/// attribution, in ledger order.
type Candidates = Vec<(String, Vec<(String, Map<String, Value>)>)>;

/// Read the recipient's candidate inputs and fingerprint every candidate, before any lock.
pub(crate) async fn observe(
    pool: &Pool,
    recipient: Option<Uuid>,
    task_id: &str,
    probe: Option<&dyn CheckoutProbe>,
) -> Result<Observed, WriteError> {
    let mut observed = Observed {
        inputs: Map::new(),
        current: None,
        binding: None,
    };
    let Some(recipient) = recipient else {
        return Ok(observed);
    };
    observed.inputs = pool
        .transaction(None, async |tx| read_inputs(tx, recipient).await)
        .await?;
    match (candidates(&observed.inputs, task_id), probe) {
        (Some(chosen), _) if chosen.is_empty() => observed.current = Some(BTreeMap::new()),
        (Some(chosen), Some(probe)) => {
            if let Some(binding) = CheckoutBinding::read(pool, recipient).await? {
                observed.current =
                    fingerprints(probe, &recipient.to_string(), binding.path(), chosen).await;
                observed.binding = observed.current.is_some().then_some(binding);
            }
        }
        _ => {}
    }
    Ok(observed)
}

/// The probe's answers for the one candidate root, asked only when that root is `stored`, the
/// checkout `recipient`'s rows select, and the one trusted code binds it to, and every
/// candidate path is confined to it.
async fn fingerprints(
    probe: &dyn CheckoutProbe,
    recipient: &str,
    stored: &str,
    chosen: Candidates,
) -> Option<BTreeMap<String, BTreeMap<String, Fingerprint>>> {
    let [(root, records)] = <[_; 1]>::try_from(chosen).ok()?;
    let paths: BTreeSet<String> = records.into_iter().map(|(path, _)| path).collect();
    if root != stored || !paths.iter().all(|path| confined(path)) {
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

/// Under the transfer lock, writing nothing: whether the rows binding the recipient to the
/// checkout the probe read still say what [`observe`] read. True when the probe read none.
pub(crate) async fn bound(tx: &Transaction<'_>, observed: &Observed) -> Result<bool, WriteError> {
    match &observed.binding {
        Some(binding) => binding.holds(tx).await,
        None => Ok(true),
    }
}

/// Under the transfer lock: keep everything when a candidate went unobserved, else adopt the
/// unchanged candidates and settle the pending ledger. False, with nothing written, when the
/// ledger or the observed checkout's binding has changed since [`observe`], or the binding
/// cannot be proven; the caller refuses.
pub(crate) async fn adopt(
    tx: &Transaction<'_>,
    recipient: Uuid,
    task_id: &str,
    observed: &Observed,
) -> Result<bool, WriteError> {
    if !bound(tx, observed).await? {
        return Ok(false);
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64());
    let unmoved = mutate_in(tx, recipient, KEYS, false, |variables| {
        if inputs(variables) != observed.inputs {
            return (false, false);
        }
        // Python raises before its mutation commits, so a refusal anywhere keeps every write out.
        let settled = observed.current.as_ref().and_then(|current| {
            let mut draft = variables.clone();
            let changed = settle(&mut draft, task_id, plan(variables, task_id, current)?, now)?;
            Some((draft, changed))
        });
        match settled {
            Some((draft, changed)) => {
                *variables = draft;
                (true, changed)
            }
            None => (true, false),
        }
    })
    .await?;
    Ok(unmoved)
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

/// Each root's candidates, or `None` where Python raises reading a root's dirty or held paths.
fn candidates(variables: &Map<String, Value>, task_id: &str) -> Option<Candidates> {
    let Some(Value::Object(pending)) = variables.get(PENDING) else {
        return Some(Vec::new());
    };
    let dirty = object(variables.get(DIRTY));
    let live = object(variables.get(LIVE_STARTS));
    let mut chosen_roots = Vec::new();
    for (root, records) in pending {
        let Value::Object(records) = records else {
            continue;
        };
        let still_dirty = members(dirty.get(root))?;
        let mut held = BTreeSet::new();
        for (other, checkouts) in &live {
            if other != task_id
                && let Value::Object(checkouts) = checkouts
            {
                held.extend(members(checkouts.get(root))?);
            }
        }
        let chosen: Vec<(String, Map<String, Value>)> = records
            .iter()
            .filter(|(path, _)| still_dirty.contains(*path) && !held.contains(*path))
            .filter_map(|(path, record)| Some((path.clone(), record.as_object()?.clone())))
            .collect();
        if !chosen.is_empty() {
            chosen_roots.push((root.clone(), chosen));
        }
    }
    Some(chosen_roots)
}

/// One root's unchanged candidates, sorted, with the digests and stamp to attribute.
struct Adoption {
    root: String,
    paths: Vec<String>,
    digests: Map<String, Value>,
    stamp: f64,
}

/// Every root's adoption, or `None` when a root's candidates cannot be read or an adopted
/// record's `edited_at` is one Python cannot convert or persist: its adoption raises before
/// any write.
fn plan(
    variables: &Map<String, Value>,
    task_id: &str,
    current: &BTreeMap<String, BTreeMap<String, Fingerprint>>,
) -> Option<Vec<Adoption>> {
    let mut adoptions = Vec::new();
    for (root, records) in candidates(variables, task_id)? {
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

/// Settle the pending ledger and attribute each adoption. Returns whether anything changed, or
/// `None` where Python's attribution raises, with `variables` then partly written.
fn settle(
    variables: &mut Map<String, Value>,
    task_id: &str,
    adoptions: Vec<Adoption>,
    now: f64,
) -> Option<bool> {
    let previous = variables.insert(PENDING.to_owned(), Value::Null);
    let mut changed = previous != Some(Value::Null);
    for adoption in adoptions {
        let Adoption {
            root,
            paths,
            digests,
            stamp,
        } = adoption;
        attribute(variables, task_id, &paths, &root, digests, stamp, now)?;
        changed = true;
    }
    Some(changed)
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
/// `None` where Python raises.
fn attribute(
    variables: &mut Map<String, Value>,
    task_id: &str,
    paths: &[String],
    root: &str,
    digests: Map<String, Value>,
    stamp: f64,
    now: f64,
) -> Option<()> {
    record_live_starts(variables, task_id, paths, root, stamp)?;
    transfer_live_checkout_paths(variables, task_id, paths, root)?;

    let mut files = object(variables.get("task_edited_files"));
    let stored = match files.get(task_id) {
        Some(Value::String(path)) if !path.is_empty() => vec![path.clone()],
        Some(Value::Array(items)) => stored_paths(items)?,
        Some(other) if truthy(other) => return None,
        _ => Vec::new(),
    };
    files.insert(task_id.to_owned(), extended(stored, paths));
    variables.insert("task_edited_files".to_owned(), Value::Object(files));

    // Path times admit a boolean prior as a number; checkout times exclude it.
    raise_times(
        variables,
        "task_edited_file_times",
        task_id,
        None,
        paths,
        stamp,
        true,
    );
    raise_times(
        variables,
        "task_edited_checkout_times",
        task_id,
        Some(root),
        paths,
        stamp,
        false,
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
        let stored = match task_checkouts.get(root) {
            Some(Value::Array(items)) => stored_paths(items)?,
            _ => Vec::new(),
        };
        task_checkouts.insert(root.to_owned(), extended(stored, paths));
        checkouts.insert(task_id.to_owned(), Value::Object(task_checkouts));
        variables.insert(ledger.to_owned(), Value::Object(checkouts));
    }
    Some(())
}

/// `record_task_live_edit_starts` (:469-477): keep each path's earliest stamp, a boolean prior
/// compared as the number Python reads it as. `None` where a stored level is not a dict, which
/// Python's `setdefault` chain raises on.
fn record_live_starts(
    variables: &mut Map<String, Value>,
    task_id: &str,
    paths: &[String],
    root: &str,
    stamp: f64,
) -> Option<()> {
    let mut starts = stored_object(variables.get(LIVE_STARTS))?;
    let mut task_starts = stored_object(starts.get(task_id))?;
    let mut checkout = stored_object(task_starts.get(root))?;
    for path in paths {
        let kept = checkout
            .get(path)
            .filter(|prior| number(prior, true).is_some_and(|prior| prior <= stamp))
            .cloned();
        checkout.insert(path.clone(), kept.unwrap_or_else(|| Value::from(stamp)));
    }
    task_starts.insert(root.to_owned(), Value::Object(checkout));
    starts.insert(task_id.to_owned(), Value::Object(task_starts));
    variables.insert(LIVE_STARTS.to_owned(), Value::Object(starts));
    Some(())
}

/// `transfer_live_checkout_paths` (:497-524): every other task loses the paths in `root`
/// from its live checkout ledger and its live starts. `None` where Python raises.
fn transfer_live_checkout_paths(
    variables: &mut Map<String, Value>,
    task_id: &str,
    paths: &[String],
    root: &str,
) -> Option<()> {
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
            // `path not in moved` raises on an unhashable member.
            if files
                .iter()
                .any(|path| matches!(path, Value::Array(_) | Value::Object(_)))
            {
                return None;
            }
            let before = files.len();
            files.retain(|path| !moved(path));
            if files.is_empty() && files.len() != before {
                checkouts.remove(root);
            }
        }
    }
    if let Some(Value::Object(starts)) = variables.get_mut(LIVE_STARTS) {
        let others: Vec<String> = starts.keys().filter(|id| *id != task_id).cloned().collect();
        for other in others {
            let Some(checkouts) = starts.get_mut(&other) else {
                continue;
            };
            if !release_live_starts(checkouts, paths, root)? {
                starts.remove(&other);
            }
        }
    }
    Some(())
}

/// `release_task_live_edit_starts` (:480-494) on another task's entry: drop the paths from its
/// `root` starts. Returns whether the entry stays (Python drops a falsy one), or `None` where
/// Python raises: `list()` of a scalar or null, a `root` member of a list or string (indexed by
/// `root`), or a `root` entry that is not a dict.
fn release_live_starts(checkouts: &mut Value, paths: &[String], root: &str) -> Option<bool> {
    match checkouts {
        Value::Object(checkouts) => {
            if let Some(stored) = checkouts.get_mut(root) {
                let Value::Object(root_starts) = stored else {
                    return None;
                };
                for path in paths {
                    root_starts.remove(path);
                }
                if root_starts.is_empty() {
                    checkouts.remove(root);
                }
            }
            Some(!checkouts.is_empty())
        }
        Value::Array(items) => {
            (!items.iter().any(|item| item.as_str() == Some(root))).then_some(!items.is_empty())
        }
        Value::String(text) => (!text
            .chars()
            .any(|character| root.chars().eq(std::iter::once(character))))
        .then_some(!text.is_empty()),
        Value::Null | Value::Bool(_) | Value::Number(_) => None,
    }
}

/// `max(previous, stamp)` per path under `[task_id]` (and `[root]`), or `stamp` when the
/// previous value is not a number; a boolean counts as one only with `admit_bool`.
fn raise_times(
    variables: &mut Map<String, Value>,
    key: &str,
    task_id: &str,
    root: Option<&str>,
    paths: &[String],
    stamp: f64,
    admit_bool: bool,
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
            .and_then(|previous| number(previous, admit_bool))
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

/// `mapping.setdefault(key, {})`, copied: `None` where the stored value is not a dict.
fn stored_object(value: Option<&Value>) -> Option<Map<String, Value>> {
    match value {
        None => Some(Map::new()),
        Some(Value::Object(map)) => Some(map.clone()),
        Some(_) => None,
    }
}

/// A stored time as Python's `isinstance(value, (int, float))` reads it. `bool` subclasses
/// `int`; `admit_bool` says whether the caller keeps that.
fn number(value: &Value, admit_bool: bool) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::Bool(flag) if admit_bool => Some(f64::from(u8::from(*flag))),
        _ => None,
    }
}

/// The paths in `set(value or [])`: a string gives its characters, an array its strings and an
/// object its keys. `None` where Python raises: a truthy scalar, or an array or object member.
fn members(value: Option<&Value>) -> Option<BTreeSet<String>> {
    match value {
        None => Some(BTreeSet::new()),
        Some(value) if !truthy(value) => Some(BTreeSet::new()),
        Some(Value::Null | Value::Bool(_) | Value::Number(_)) => None,
        Some(Value::String(text)) => Some(text.chars().map(String::from).collect()),
        Some(Value::Object(map)) => Some(map.keys().cloned().collect()),
        Some(Value::Array(items)) => {
            let mut paths = BTreeSet::new();
            for item in items {
                match item {
                    Value::String(path) => {
                        paths.insert(path.clone());
                    }
                    Value::Array(_) | Value::Object(_) => return None,
                    Value::Null | Value::Bool(_) | Value::Number(_) => {}
                }
            }
            Some(paths)
        }
    }
}

/// Python's truth value of a stored value.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// A stored path list as `str(file) for file in stored if file` reads it: non-empty strings,
/// first occurrence kept, falsy members dropped. `None` for a truthy non-string, which Python
/// rewrites as `str()` text; refusing keeps that attribution instead of imitating Python's
/// repr (ruling 669b4ab5).
fn stored_paths(items: &[Value]) -> Option<Vec<String>> {
    let mut list: Vec<String> = Vec::new();
    for item in items {
        match item {
            Value::String(path) if !path.is_empty() => {
                if !list.contains(path) {
                    list.push(path.clone());
                }
            }
            item if truthy(item) => return None,
            _ => {}
        }
    }
    Some(list)
}

fn extended(mut list: Vec<String>, paths: &[String]) -> Value {
    for path in paths {
        if !list.contains(path) {
            list.push(path.clone());
        }
    }
    Value::Array(list.into_iter().map(Value::String).collect())
}
