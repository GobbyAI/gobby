//! Build and persist the workerless active configuration document.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use gobby_core::config::{exact_key_default, is_removed_key};
use gobby_core::embedding_generation::{EmbeddingConfigRow, EmbeddingGenerationSnapshot};
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use openssl::sha::Sha256;
use serde_json::{Map, Value};
use tokio::time::{Instant, timeout_at};

use crate::config::{ActiveState, FailedLiveKey, SealedBinding, StateDocument};
use crate::config_write::{ConfigWriteError, locked_revision, read_stored};
use crate::json;
use crate::secrets::{SecretError, SecretStore};
use crate::validation::candidate::{Binding, StoredConfig, desired_config};
use crate::validation::carrier;

const DB_BUDGET: Duration = Duration::from_secs(5);

// Keep driver, validation and secret errors out of publisher diagnostics.
#[derive(Debug, thiserror::Error)]
pub enum PublicationError {
    #[error("active configuration storage is unavailable")]
    Database,
    #[error("stored configuration is invalid")]
    InvalidConfiguration,
    #[error("active configuration bindings are unavailable")]
    Bindings,
}

impl From<TransactionError> for PublicationError {
    fn from(_: TransactionError) -> Self {
        Self::Database
    }
}

impl From<SecretError> for PublicationError {
    fn from(_: SecretError) -> Self {
        Self::Bindings
    }
}

impl From<ConfigWriteError> for PublicationError {
    fn from(error: ConfigWriteError) -> Self {
        match error {
            ConfigWriteError::Database(_) => Self::Database,
            ConfigWriteError::Secret(_) => Self::Bindings,
            _ => Self::InvalidConfiguration,
        }
    }
}

/// Prepare boot or a newer stored revision. The caller holds the serving lease.
pub async fn prepare(
    pool: &Pool,
    secrets: &SecretStore,
    token: &str,
    previous: Option<&ActiveState>,
) -> Result<Option<ActiveState>, PublicationError> {
    let deadline = Instant::now() + DB_BUDGET;
    let captured = pool
        .transaction_until(deadline, None, async |tx| {
            let revision = locked_revision(tx).await?;
            if previous.is_some_and(|prior| prior.revision >= revision) {
                return Ok(None);
            }
            let revisions = registry_rows(tx, previous.is_none()).await?;
            let stored = read_stored(tx, secrets, revision).await?;
            Ok::<_, PublicationError>(Some((revision, revisions, stored)))
        })
        .await?;
    let Some((revision, revisions, stored)) = captured else {
        return Ok(None);
    };
    desired_config(&stored).map_err(|_| PublicationError::InvalidConfiguration)?;
    let overrides = overrides(&stored, revision, &revisions)?;
    let bindings = timeout_at(deadline, seal_bindings(secrets, token, stored.bindings))
        .await
        .map_err(|_| PublicationError::Bindings)??;
    let mut values: Map<String, Value> = carrier()
        .specs()
        .iter()
        .filter(|spec| !spec.is_pattern())
        .filter_map(|spec| {
            exact_key_default(spec.key()).map(|value| (spec.key().to_owned(), value.clone()))
        })
        .collect();
    values.extend(overrides.clone());
    let mut document = StateDocument {
        active_values: values.clone(),
        desired_values: values,
        desired_overrides: overrides,
        pending_restart_keys: Vec::new(),
        failed_live_keys: BTreeMap::new(),
        active_bindings: bindings.clone(),
        desired_bindings: bindings,
    };
    if let Some(previous) = previous {
        keep_restart_values(&mut document, &previous.document)?;
    }
    Ok(Some(ActiveState { revision, document }))
}

async fn registry_rows(
    tx: &Transaction<'_>,
    reconcile: bool,
) -> Result<BTreeMap<String, i64>, PublicationError> {
    let mut revisions = BTreeMap::new();
    for row in tx
        .query("SELECT key, is_secret, revision FROM config_store", &[])
        .await?
    {
        let key: String = row.try_get(0).map_err(TransactionError::from)?;
        if reconcile && is_removed_key(&key) {
            tx.execute("DELETE FROM config_store WHERE key = $1", &[&key])
                .await?;
            continue;
        }
        let (spec, matched) = carrier()
            .resolve(&key)
            .map_err(|_| PublicationError::InvalidConfiguration)?;
        let secret: bool = row.try_get(1).map_err(TransactionError::from)?;
        let expected = spec.is_secret(&matched);
        if reconcile && secret != expected {
            tx.execute(
                "UPDATE config_store SET is_secret = $1 WHERE key = $2",
                &[&expected, &key],
            )
            .await?;
        }
        revisions.insert(key, row.try_get(2).map_err(TransactionError::from)?);
    }
    Ok(revisions)
}

fn overrides(
    stored: &StoredConfig,
    revision: i64,
    revisions: &BTreeMap<String, i64>,
) -> Result<Map<String, Value>, PublicationError> {
    let mut values = Map::new();
    let mut rows = Vec::new();
    for (key, value) in &stored.overrides {
        let value: Value = serde_json::from_str(&json::dumps(value))
            .map_err(|_| PublicationError::InvalidConfiguration)?;
        if key.starts_with("ai.embeddings.") {
            rows.push(EmbeddingConfigRow {
                key: key.clone(),
                value: value.clone(),
                revision: *revisions
                    .get(key)
                    .ok_or(PublicationError::InvalidConfiguration)?,
            });
        }
        values.insert(key.clone(), value);
    }
    EmbeddingGenerationSnapshot::from_rows(revision, rows)
        .verified_completion()
        .map_err(|_| PublicationError::InvalidConfiguration)?;
    Ok(values)
}

async fn seal_bindings(
    secrets: &SecretStore,
    token: &str,
    bindings: BTreeMap<String, Binding>,
) -> Result<BTreeMap<String, SealedBinding>, PublicationError> {
    let mut sealed = BTreeMap::new();
    for (key, binding) in bindings {
        let plaintext = binding.plaintext.as_deref();
        let mut sha = Sha256::new();
        sha.update(&[u8::from(plaintext.is_some())]);
        if let Some(plaintext) = plaintext {
            sha.update(plaintext.as_bytes());
        }
        let fingerprint: String = sha
            .finish()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let ciphertext = if let Some(plaintext) = plaintext {
            let aad = format!("config-binding:{token}:{key}:{fingerprint}");
            Some(secrets.seal(plaintext.as_bytes(), aad.as_bytes()).await?)
        } else {
            None
        };
        sealed.insert(
            key,
            SealedBinding {
                reference: binding.reference,
                fingerprint,
                sealed: ciphertext,
            },
        );
    }
    Ok(sealed)
}

fn keep_restart_values(
    next: &mut StateDocument,
    previous: &StateDocument,
) -> Result<(), PublicationError> {
    for key in keys(next, Some(previous)) {
        let (spec, _) = carrier()
            .resolve(&key)
            .map_err(|_| PublicationError::InvalidConfiguration)?;
        if spec.activation() == "restart_required" {
            if changed(next, previous, &key) {
                next.pending_restart_keys.push(key.clone());
            }
            restore(next, previous, &key);
        }
    }
    Ok(())
}

fn keys(next: &StateDocument, previous: Option<&StateDocument>) -> BTreeSet<String> {
    next.desired_values
        .keys()
        .chain(next.desired_bindings.keys())
        .chain(previous.into_iter().flat_map(|prior| {
            prior
                .active_values
                .keys()
                .chain(prior.active_bindings.keys())
        }))
        .cloned()
        .collect()
}

fn changed(next: &StateDocument, previous: &StateDocument, key: &str) -> bool {
    fn fingerprint(value: Option<&SealedBinding>) -> Option<&str> {
        value.map(|value| value.fingerprint.as_str())
    }
    next.desired_values.get(key) != previous.active_values.get(key)
        || fingerprint(next.desired_bindings.get(key))
            != fingerprint(previous.active_bindings.get(key))
}

fn restore(next: &mut StateDocument, previous: &StateDocument, key: &str) {
    match previous.active_values.get(key) {
        Some(value) => next.active_values.insert(key.to_owned(), value.clone()),
        None => next.active_values.remove(key),
    };
    match previous.active_bindings.get(key) {
        Some(value) => next.active_bindings.insert(key.to_owned(), value.clone()),
        None => next.active_bindings.remove(key),
    };
}

/// Record a real subscriber rejection using the previous live values and bindings.
pub fn reject_live(
    next: &mut ActiveState,
    previous: Option<&ActiveState>,
    subscriber: &str,
    boot_keys: fn(&str) -> bool,
) {
    let prior = previous.map(|state| &state.document);
    let document = &mut next.document;
    for key in keys(document, prior) {
        if !document.pending_restart_keys.contains(&key)
            && prior.map_or_else(|| boot_keys(&key), |prior| changed(document, prior, &key))
        {
            if let Some(prior) = prior {
                restore(document, prior, &key);
            }
            document.failed_live_keys.insert(
                key,
                FailedLiveKey {
                    revision: next.revision,
                    subscriber: subscriber.to_owned(),
                },
            );
        }
    }
}

/// Atomically replace the deployment publication unless a newer one already exists.
pub async fn publish(
    pool: &Pool,
    token: &str,
    state: &ActiveState,
) -> Result<bool, PublicationError> {
    let document = serde_json::to_value(&state.document)
        .map_err(|_| PublicationError::InvalidConfiguration)?;
    pool.transaction_until(Instant::now() + DB_BUDGET, None, async |tx| {
        let written = tx
            .execute(
                "INSERT INTO config_active_state (deployment_token, revision, state)
             VALUES ($1, $2, $3)
             ON CONFLICT (deployment_token) DO UPDATE
             SET revision = EXCLUDED.revision, state = EXCLUDED.state, published_at = now()
             WHERE config_active_state.revision <= EXCLUDED.revision",
                &[&token, &state.revision, &document],
            )
            .await?;
        Ok(written != 0)
    })
    .await
}
