//! The audited config writer: `ConfigMutations._apply` as one transaction under the
//! advisory lock every config and embedding-switch mutation takes.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use gobby_core::config::{
    CapturedConfig, EffectiveValue, classify_effective_values, embedding_keys,
};
use gobby_core::postgres_pool::{LockTarget, Pool, Transaction, TransactionError};

use crate::json::{self, Json};
use crate::pystr::repr;
use crate::secret_write::{self, SecretWriteError, normalize_secret_name};
use crate::secrets::SecretStore;
use crate::validation::candidate::{
    Accepted, Binding, CandidateError, ConfigPatch, REFERENCE, SecretUpdate, StoredConfig,
    validate_candidate,
};
use crate::validation::{Resolved, ValueError, carrier, validate_value};

/// The largest integer JSON readers in every language hold exactly.
pub(crate) const MAX_REVISION: i64 = (1 << 53) - 1;

/// The keys only an embedding switch changes.
const EMBEDDING_STRUCTURE: [&str; 5] = [
    embedding_keys::AI_API_BASE,
    "ai.embeddings.catalog_key",
    embedding_keys::AI_DIM,
    embedding_keys::AI_MODEL,
    embedding_keys::AI_QUERY_PREFIX,
];
const EMBEDDING_JOURNAL: &str = "ai.embeddings.switch_run";
/// The canonical secret name for the embedding API key.
const EMBEDDING_SECRET: &str = "embeddings_api_key";
/// The proof an embedding switch leaves when it completes.
const EMBEDDING_COMPLETED: &str = "ai.embeddings.completed_switch";

/// Python's `EmbeddingSwitchJournalMutation`.
struct ConfigMutation;

impl LockTarget for ConfigMutation {
    fn priority(&self) -> i32 {
        800
    }

    fn keys(&self) -> Vec<String> {
        vec!["embedding_switch_journal_mutation".to_string()]
    }
}

/// One requested write.
#[derive(Clone, Copy)]
pub struct ConfigWrite<'a> {
    pub patch: &'a ConfigPatch,
    pub expected_revision: i64,
    /// Who writes, as the changed rows record it.
    pub source: &'a str,
    /// Whether restricted and managed keys may change.
    pub allow_internal: bool,
    /// Replace this namespace: its stored keys that the patch does not name are unset,
    /// except managed ones. `daemon` is every key that feeds the daemon config.
    pub namespace: Option<&'a str>,
}

/// The revision after a write, and the keys it changed.
#[derive(Debug)]
pub struct Committed {
    pub revision: i64,
    pub changed: BTreeSet<String>,
}

/// The stored config at one revision.
pub struct Snapshot {
    pub revision: i64,
    pub stored: StoredConfig,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigWriteError {
    /// Python's `ConfigValidationError`.
    #[error("{message}")]
    Invalid {
        message: String,
        key: Option<String>,
    },
    #[error("Configuration revision conflict: expected {expected}, current revision is {actual}")]
    Conflict { expected: i64, actual: i64 },
    /// An embedding switch owns the keys the patch touches.
    #[error("{0}")]
    Blocked(String),
    #[error("Configuration revision {MAX_REVISION} cannot be advanced")]
    Exhausted,
    /// A stored key that more than one registry pattern matches.
    #[error("Ambiguous configuration key: {key}")]
    Ambiguous { key: String },
    /// The stored config, not the request, cannot be read or judged.
    #[error("{0}")]
    Internal(String),
    #[error(transparent)]
    Secret(SecretWriteError),
    #[error(transparent)]
    Database(#[from] TransactionError),
}

impl From<SecretWriteError> for ConfigWriteError {
    fn from(error: SecretWriteError) -> Self {
        match error {
            SecretWriteError::Database(error) => ConfigWriteError::Database(error),
            other => ConfigWriteError::Secret(other),
        }
    }
}

impl From<CandidateError> for ConfigWriteError {
    fn from(error: CandidateError) -> Self {
        match error {
            CandidateError::Invalid { message, key } => ConfigWriteError::Invalid { message, key },
            CandidateError::Internal(message) => ConfigWriteError::Internal(message),
            CandidateError::Secret(error) => error.into(),
        }
    }
}

fn invalid(message: String, key: Option<&str>) -> ConfigWriteError {
    ConfigWriteError::Invalid {
        message,
        key: key.map(str::to_string),
    }
}

/// Applies `write` in its own transaction.
pub async fn commit(
    pool: &Pool,
    store: &SecretStore,
    write: &ConfigWrite<'_>,
) -> Result<Committed, ConfigWriteError> {
    check_request(write)?;
    // Loaded now to keep a slow key derivation out of the locks. Only a write that meets a
    // secret needs the key, and that one tries again and reports the failure.
    let _ = store.preload().await;
    pool.transaction(None, async |tx| apply(tx, store, write, None).await)
        .await
}

/// Applies `write` inside the caller's transaction.
pub async fn commit_in(
    tx: &Transaction<'_>,
    store: &SecretStore,
    write: &ConfigWrite<'_>,
) -> Result<Committed, ConfigWriteError> {
    check_request(write)?;
    apply(tx, store, write, None).await
}

/// Applies `patch` inside the caller's transaction for the embedding switch `run_id`, which
/// must own the stored journal. It may name the keys only a switch changes, the journal and
/// the completion proof.
pub async fn commit_switch_in(
    tx: &Transaction<'_>,
    store: &SecretStore,
    run_id: &str,
    patch: &ConfigPatch,
    expected_revision: i64,
) -> Result<Committed, ConfigWriteError> {
    let write = ConfigWrite {
        patch,
        expected_revision,
        source: "embedding_switch",
        allow_internal: true,
        namespace: None,
    };
    check_request(&write)?;
    let own = |key: &String| {
        EMBEDDING_STRUCTURE.contains(&key.as_str())
            || key == EMBEDDING_JOURNAL
            || key == EMBEDDING_COMPLETED
    };
    if !patch.secrets.is_empty() || !patch.keys().all(own) {
        return Err(invalid(
            "Embedding switch owner may write only canonical embedding values".to_string(),
            None,
        ));
    }
    apply(tx, store, &write, Some(run_id)).await
}

/// Takes the mutation lock and the revision row's, then reads the stored config.
pub async fn locked_snapshot(
    tx: &Transaction<'_>,
    store: &SecretStore,
) -> Result<Snapshot, ConfigWriteError> {
    let revision = locked_revision(tx).await?;
    Ok(Snapshot {
        revision,
        stored: read_stored(tx, store, revision).await?,
    })
}

pub(crate) async fn compare_snapshot(
    tx: &Transaction<'_>,
    store: &SecretStore,
) -> Result<Snapshot, ConfigWriteError> {
    let row = tx
        .query_one("SELECT revision FROM config_state WHERE id = true", &[])
        .await?;
    let revision = row.try_get(0).map_err(TransactionError::from)?;
    Ok(Snapshot {
        revision,
        stored: read_stored(tx, store, revision).await?,
    })
}

/// Validates an unscoped public PATCH against a read-only snapshot.
pub(crate) async fn compare_patch(
    tx: &Transaction<'_>,
    store: &SecretStore,
    patch: &ConfigPatch,
    snapshot: &Snapshot,
) -> Result<BTreeSet<String>, ConfigWriteError> {
    check_overlap(patch)?;
    let (_, changed) = plan_patch(tx, store, patch, &snapshot.stored, false, None).await?;
    Ok(changed)
}

/// Applies `write` for the embedding switch `switch`, or for any other writer.
async fn apply(
    tx: &Transaction<'_>,
    store: &SecretStore,
    write: &ConfigWrite<'_>,
    switch: Option<&str>,
) -> Result<Committed, ConfigWriteError> {
    let revision = locked_revision(tx).await?;
    if revision != write.expected_revision {
        return Err(ConfigWriteError::Conflict {
            expected: write.expected_revision,
            actual: revision,
        });
    }
    let stored = read_stored(tx, store, revision).await?;
    let mut patch = Cow::Borrowed(write.patch);
    if let Some(namespace) = write.namespace {
        let unnamed = unnamed_keys(&patch, &stored, namespace)?;
        patch.to_mut().unset.extend(unnamed);
    }
    let patch = patch.as_ref();
    let (accepted, changed) =
        plan_patch(tx, store, patch, &stored, write.allow_internal, switch).await?;
    if changed.is_empty() {
        return Ok(Committed { revision, changed });
    }
    if revision == MAX_REVISION {
        return Err(ConfigWriteError::Exhausted);
    }
    let next = revision + 1;
    let rows = Rows {
        tx,
        source: write.source,
        revision: next,
    };
    write_changes(rows, store, patch, &accepted, &changed, &stored).await?;
    tx.execute(
        "UPDATE config_state SET revision = $1 WHERE id = true",
        &[&next],
    )
    .await?;
    tx.execute(
        "SELECT pg_notify('gobby_config_changed', $1)",
        &[&next.to_string()],
    )
    .await?;
    Ok(Committed {
        revision: next,
        changed,
    })
}

async fn plan_patch(
    tx: &Transaction<'_>,
    store: &SecretStore,
    patch: &ConfigPatch,
    stored: &StoredConfig,
    allow_internal: bool,
    switch: Option<&str>,
) -> Result<(Accepted, BTreeSet<String>), ConfigWriteError> {
    admit(patch, stored, switch)?;
    let secrets = named_secrets(tx, store, patch, stored).await;
    let accepted = validate_candidate(patch, stored, secrets, allow_internal)?;
    let changed = effective_changes(patch, &accepted, stored)?;
    Ok((accepted, changed))
}

/// What is wrong with the request whatever is stored.
fn check_request(write: &ConfigWrite<'_>) -> Result<(), ConfigWriteError> {
    if write
        .namespace
        .is_some_and(|namespace| namespace.is_empty() || namespace.contains('.'))
    {
        return Err(invalid(
            "Configuration namespace must be one non-empty segment".to_string(),
            None,
        ));
    }
    if !(0..=MAX_REVISION).contains(&write.expected_revision) {
        return Err(invalid(
            format!("expected_revision must be between 0 and {MAX_REVISION}"),
            None,
        ));
    }
    check_overlap(write.patch)
}

fn check_overlap(patch: &ConfigPatch) -> Result<(), ConfigWriteError> {
    let values: BTreeSet<&String> = patch.values.iter().map(|(key, _)| key).collect();
    let secrets: BTreeSet<&String> = patch.secrets.iter().map(|(key, _)| key).collect();
    let overlap: BTreeSet<&String> = values
        .intersection(&secrets)
        .copied()
        .chain(
            patch
                .unset
                .iter()
                .filter(|key| values.contains(key) || secrets.contains(key)),
        )
        .collect();
    if overlap.is_empty() {
        return Ok(());
    }
    Err(invalid(
        format!(
            "Configuration patch operations overlap: {}",
            repr_list(overlap)
        ),
        None,
    ))
}

/// Python's `repr` of a list of strings.
fn repr_list<'a>(items: impl IntoIterator<Item = &'a String>) -> String {
    let items: Vec<String> = items.into_iter().map(|item| repr(item)).collect();
    format!("[{}]", items.join(", "))
}

pub(crate) async fn locked_revision(tx: &Transaction<'_>) -> Result<i64, ConfigWriteError> {
    tx.acquire_lock(&ConfigMutation).await?;
    let row = tx
        .query_opt(
            "SELECT revision FROM config_state WHERE id = true FOR UPDATE",
            &[],
        )
        .await?
        .ok_or_else(|| {
            ConfigWriteError::Internal("Configuration revision state is missing".to_string())
        })?;
    let revision: i64 = row.try_get(0).map_err(TransactionError::from)?;
    if !(0..=MAX_REVISION).contains(&revision) {
        return Err(ConfigWriteError::Internal(format!(
            "Configuration revision is outside the safe domain: {revision}"
        )));
    }
    Ok(revision)
}

/// `ConfigRepository.snapshot_from_rows`.
pub(crate) async fn read_stored(
    tx: &Transaction<'_>,
    store: &SecretStore,
    revision: i64,
) -> Result<StoredConfig, ConfigWriteError> {
    let rows = tx
        .query(
            "SELECT key, value, revision FROM config_store ORDER BY key",
            &[],
        )
        .await?;
    let mut stored = StoredConfig {
        overrides: Vec::with_capacity(rows.len()),
        bindings: BTreeMap::new(),
    };
    for row in rows {
        let key: String = row.try_get(0).map_err(TransactionError::from)?;
        let text: String = row.try_get(1).map_err(TransactionError::from)?;
        let row_revision: i64 = row.try_get(2).map_err(TransactionError::from)?;
        let (spec, matched) = resolve_stored(&key)?;
        if !(0..=revision).contains(&row_revision) {
            return Err(ConfigWriteError::Internal(format!(
                "Configuration row {} revision {row_revision} exceeds global revision {revision}",
                repr(&key)
            )));
        }
        let value = json::parse(text.as_bytes()).map_err(|_| {
            ConfigWriteError::Internal(format!("Invalid JSON for configuration key {}", repr(&key)))
        })?;
        if spec.is_reference(&matched) {
            let reference = stored_reference(&key, &value)?;
            let name = &reference[REFERENCE.len()..];
            let binding = Binding {
                reference: reference.to_string(),
                plaintext: secret_write::get(tx, store, name).await?,
            };
            stored.bindings.insert(key.clone(), binding);
        }
        stored.overrides.push((key, value));
    }
    Ok(stored)
}

fn resolve_stored(key: &str) -> Result<Resolved, ConfigWriteError> {
    carrier().resolve(key).map_err(|error| match error {
        ValueError::AmbiguousKey(key) => ConfigWriteError::Ambiguous { key },
        _ => ConfigWriteError::Internal(format!("Unknown stored configuration key: {key}")),
    })
}

fn stored_reference<'a>(key: &str, value: &'a Json) -> Result<&'a str, ConfigWriteError> {
    let problem = match value {
        Json::Str(reference) if reference == REFERENCE => "an empty reference",
        Json::Str(reference) if reference.starts_with(REFERENCE) => return Ok(reference),
        _ => "no reference",
    };
    Err(ConfigWriteError::Internal(format!(
        "Secret configuration key {} has {problem}",
        repr(key)
    )))
}

/// `_resolve` of a key the request names.
fn resolve_requested(key: &str) -> Result<Resolved, ConfigWriteError> {
    carrier().resolve(key).map_err(|error| match error {
        ValueError::AmbiguousKey(key) => ConfigWriteError::Ambiguous { key },
        _ => invalid(format!("Unknown configuration key: {key}"), Some(key)),
    })
}

/// `_scoped_patch`: the stored keys that replacing `namespace` with `patch` unsets.
fn unnamed_keys(
    patch: &ConfigPatch,
    stored: &StoredConfig,
    namespace: &str,
) -> Result<BTreeSet<String>, ConfigWriteError> {
    let within = |key: &str| -> Result<bool, ConfigWriteError> {
        let (spec, _) = resolve_requested(key)?;
        Ok(if namespace == "daemon" {
            spec.feeds_daemon()
        } else {
            key.strip_prefix(namespace)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        })
    };
    let requested: BTreeSet<&String> = patch.keys().collect();
    let mut outside = Vec::new();
    for key in &requested {
        if !within(key)? {
            outside.push(*key);
        }
    }
    if !outside.is_empty() {
        return Err(invalid(
            format!(
                "Keys are outside configuration namespace {}: {}",
                repr(namespace),
                repr_list(outside)
            ),
            None,
        ));
    }
    let mut unnamed = BTreeSet::new();
    for (key, _) in &stored.overrides {
        if !requested.contains(key)
            && within(key)?
            && resolve_requested(key)?.0.activation() != "managed"
        {
            unnamed.insert(key.clone());
        }
    }
    Ok(unnamed)
}

/// Refuses a patch that an embedding switch's journal does not admit. `switch` is the run
/// that writes, if one does.
fn admit(
    patch: &ConfigPatch,
    stored: &StoredConfig,
    switch: Option<&str>,
) -> Result<(), ConfigWriteError> {
    if switch.is_none()
        && !patch
            .keys()
            .any(|key| EMBEDDING_STRUCTURE.contains(&key.as_str()))
    {
        return Ok(());
    }
    let active = journal_run(stored.value(EMBEDDING_JOURNAL))?;
    if active == switch {
        return Ok(());
    }
    Err(match (active, switch) {
        (Some(run), None) => held_by(run),
        (active, switch) => ConfigWriteError::Blocked(format!(
            "Embedding switch owner mismatch: expected {}, got {}",
            active.unwrap_or("none"),
            switch.unwrap_or("none")
        )),
    })
}

/// Takes the mutation lock for a write of the secret `name`, which is normalized. Refuses
/// the embedding API key's secret while a switch's journal holds it. Reads no other row.
pub(crate) async fn admit_secret(tx: &Transaction<'_>, name: &str) -> Result<(), ConfigWriteError> {
    tx.acquire_lock(&ConfigMutation).await?;
    if name != EMBEDDING_SECRET {
        return Ok(());
    }
    let Some(row) = tx
        .query_opt(
            "SELECT value FROM config_store WHERE key = $1 FOR UPDATE",
            &[&EMBEDDING_JOURNAL],
        )
        .await?
    else {
        return Ok(());
    };
    let text: String = row.try_get(0).map_err(TransactionError::from)?;
    let journal = json::parse(text.as_bytes()).map_err(|_| malformed_journal())?;
    match journal_run(Some(&journal))? {
        None => Ok(()),
        Some(run) => Err(held_by(run)),
    }
}

fn held_by(run: &str) -> ConfigWriteError {
    ConfigWriteError::Blocked(format!(
        "Embedding switch {run} is active; config mutation is blocked"
    ))
}

fn malformed_journal() -> ConfigWriteError {
    ConfigWriteError::Blocked("Malformed embedding switch journal".to_string())
}

/// The run that owns the stored `journal`.
fn journal_run(journal: Option<&Json>) -> Result<Option<&str>, ConfigWriteError> {
    let run = match journal {
        None | Some(Json::Null) => return Ok(None),
        Some(Json::Object(entries)) => entries.iter().find_map(|(name, value)| match value {
            // `unknown` is what Python calls a run it cannot read.
            Json::Str(run) if name == "run_id" && !run.is_empty() && run != "unknown" => {
                Some(run.as_str())
            }
            _ => None,
        }),
        Some(_) => None,
    };
    run.map(Some).ok_or_else(malformed_journal)
}

/// The secrets the patch newly points keys at, by normalized name. One that cannot be read
/// is refused when validation reaches it, after any earlier refusal.
async fn named_secrets(
    tx: &Transaction<'_>,
    store: &SecretStore,
    patch: &ConfigPatch,
    stored: &StoredConfig,
) -> BTreeMap<String, Result<String, SecretWriteError>> {
    let mut secrets = BTreeMap::new();
    for (key, value) in &patch.values {
        let Json::Str(reference) = value else {
            continue;
        };
        let Some(name) = reference.strip_prefix(REFERENCE) else {
            continue;
        };
        let bound = stored
            .bindings
            .get(key)
            .is_some_and(|binding| binding.reference == *reference);
        let points = carrier()
            .resolve(key)
            .is_ok_and(|(spec, matched)| spec.is_reference(&matched));
        if bound || !points {
            continue;
        }
        if let Some(secret) = secret_write::get(tx, store, name).await.transpose() {
            // The first failure is the cause: a failed statement fails the later reads too.
            secrets.entry(normalize_secret_name(name)).or_insert(secret);
        }
    }
    secrets
}

/// `_effective_changes`.
fn effective_changes(
    patch: &ConfigPatch,
    accepted: &Accepted,
    stored: &StoredConfig,
) -> Result<BTreeSet<String>, ConfigWriteError> {
    let mut changed: BTreeSet<String> = patch
        .unset
        .iter()
        .filter(|key| stored.value(key).is_some())
        .cloned()
        .collect();
    for (key, value) in &accepted.values {
        let current = match stored.value(key) {
            Some(value) => Some(value.clone()),
            None => default_value(key)?,
        };
        let same = match current {
            None => false,
            // A stored value the spec refuses cannot equal the accepted value, so the patch
            // repairs it rather than refusing (#27173 F3b).
            Some(current) => match validate_value(key, &current) {
                Ok(current) => json::py_eq(&current, value),
                Err(ValueError::Invalid { .. } | ValueError::NonFinite(_)) => false,
                Err(error @ ValueError::Unported { .. }) => {
                    return Err(ConfigWriteError::Internal(error.to_string()));
                }
                Err(refused) => return Err(invalid(refused.to_string(), Some(key))),
            },
        };
        if !same {
            changed.insert(key.clone());
        }
    }
    for (key, update) in &patch.secrets {
        let same = stored.bindings.get(key).is_some_and(|binding| {
            accepted.references.get(key) == Some(&binding.reference)
                && binding.plaintext.as_ref() == Some(&update.plaintext)
        });
        if !same {
            changed.insert(key.clone());
        }
    }
    Ok(changed)
}

/// The config model's declared default: what the classifier gives a key with no row.
pub(crate) fn default_value(key: &str) -> Result<Option<Json>, ConfigWriteError> {
    let nothing_stored = CapturedConfig {
        revision: 0,
        rows: Vec::new(),
    };
    let mut classified = classify_effective_values(&nothing_stored, 0, &[key])
        .map_err(|error| ConfigWriteError::Internal(error.to_string()))?;
    Ok(match classified.remove(key) {
        Some(EffectiveValue::Default(value)) => Some(Json::from(&value)),
        _ => None,
    })
}

/// The rows one write stores.
struct Rows<'a> {
    tx: &'a Transaction<'a>,
    source: &'a str,
    revision: i64,
}

impl Rows<'_> {
    async fn upsert(&self, key: &str, value: &Json) -> Result<(), ConfigWriteError> {
        let (spec, matched) = resolve_requested(key)?;
        self.tx
            .execute(
                "INSERT INTO config_store (key, value, source, is_secret, revision, updated_at) \
                 VALUES ($1, $2, $3, $4, $5, clock_timestamp()) \
                 ON CONFLICT (key) DO UPDATE SET \
                     value = EXCLUDED.value, \
                     source = EXCLUDED.source, \
                     is_secret = EXCLUDED.is_secret, \
                     revision = EXCLUDED.revision, \
                     updated_at = EXCLUDED.updated_at",
                &[
                    &key,
                    &json::dumps(value),
                    &self.source,
                    &spec.is_secret(&matched),
                    &self.revision,
                ],
            )
            .await?;
        Ok(())
    }
}

/// `_write_changes`: each group of changes in key order, then the secrets they released.
async fn write_changes(
    rows: Rows<'_>,
    store: &SecretStore,
    patch: &ConfigPatch,
    accepted: &Accepted,
    changed: &BTreeSet<String>,
    stored: &StoredConfig,
) -> Result<(), ConfigWriteError> {
    let tx = rows.tx;
    for key in patch.unset.intersection(changed) {
        tx.execute("DELETE FROM config_store WHERE key = $1", &[key])
            .await?;
    }
    let values: BTreeMap<&String, &Json> = accepted
        .values
        .iter()
        .map(|(key, value)| (key, value))
        .collect();
    for (key, value) in values {
        if changed.contains(key) {
            rows.upsert(key, value).await?;
        }
    }
    let updates: BTreeMap<&String, &SecretUpdate> = patch
        .secrets
        .iter()
        .map(|(key, update)| (key, update))
        .collect();
    for (key, update) in updates {
        if !changed.contains(key) {
            continue;
        }
        let reference = &accepted.references[key];
        let description = match &update.description {
            Some(description) if !description.is_empty() => description.clone(),
            _ => format!("Config secret for {key}"),
        };
        secret_write::set(
            tx,
            store,
            &reference[REFERENCE.len()..],
            &update.plaintext,
            &update.category,
            Some(&description),
        )
        .await?;
        rows.upsert(key, &Json::Str(reference.clone())).await?;
    }

    // An unset key has no accepted reference, so its binding is released too.
    let released: BTreeSet<String> = changed
        .iter()
        .filter_map(|key| {
            let reference = &stored.bindings.get(key)?.reference;
            (accepted.references.get(key) != Some(reference))
                .then(|| normalize_secret_name(&reference[REFERENCE.len()..]))
        })
        .collect();
    if released.is_empty() {
        return Ok(());
    }
    let retained = secret_write::find_persisted_secret_references(tx).await?;
    for name in released.difference(&retained) {
        secret_write::delete_global(tx, name).await?;
    }
    Ok(())
}
