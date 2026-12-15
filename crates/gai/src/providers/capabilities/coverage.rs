//! Provider model-context coverage. The same auditor can be invoked after
//! capability publication or metadata replacement.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use gobby_core::casefold::casefold;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use serde::Serialize;

use crate::config::AiConfigSnapshot;
use crate::llm::candidates::parse_endpoint_model_selector;
use crate::local_context::LocalContextRoute;
use crate::providers::model_metadata::metadata_identity;
use crate::registry::CLI_PROVIDERS;

pub type ModelIdentity = (String, String);

/// Python's `_LOCAL_PROVIDER_PREFIX` namespace, whose rows are never audited.
const LOCAL_NAMESPACE: &str = "__local_context__:";
/// Python's `_CLI_PROVIDERS` (`local_context_config.py:31`): the CLIs whose feature candidates
/// may route through a generation endpoint.
const ENDPOINT_CLIS: [&str; 4] = ["claude", "codex", "droid", "grok"];

#[derive(Clone, Debug)]
pub struct Candidate {
    pub provider: String,
    pub model: String,
    pub context_length: Option<i32>,
}

#[derive(Default)]
pub struct CoverageInput {
    pub models: Vec<Candidate>,
    pub registry_context: BTreeMap<String, i32>,
    pub aliases: BTreeMap<ModelIdentity, String>,
    pub excluded: BTreeSet<ModelIdentity>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Notice {
    Unresolved {
        count: usize,
        sample: Vec<String>,
        omitted: usize,
    },
    MissingTargets {
        count: usize,
        sample: Vec<String>,
        omitted: usize,
    },
    CoverageRecovered,
    AliasTargetsRecovered,
}

type Findings = BTreeMap<String, BTreeSet<String>>;

#[derive(Default)]
struct Prior {
    unresolved: Findings,
    missing_targets: Findings,
}

#[derive(Default)]
pub struct CoverageAuditor {
    prior: Mutex<Prior>,
    /// Held by a store audit across its config capture, its reads and its prior-state update.
    order: tokio::sync::Mutex<()>,
}

/// `model_metadata_alias_source_key`: the stripped, casefolded provider and model.
fn source_key(provider: &str, model: &str) -> ModelIdentity {
    (casefold(provider.trim()), casefold(model.trim()))
}

fn bounded(values: &BTreeSet<String>) -> (Vec<String>, usize) {
    (
        values.iter().take(10).cloned().collect(),
        values.len().saturating_sub(10),
    )
}

impl CoverageAuditor {
    /// Observe an input snapshot, reporting only changed sets (including recovery).
    pub fn audit(&self, input: &CoverageInput) -> Vec<Notice> {
        let mut unresolved = Findings::new();
        let mut missing_targets = Findings::new();
        // Alias and exclusion keys fold case; a target keeps its configured spelling.
        let aliases: BTreeMap<_, _> = input
            .aliases
            .iter()
            .map(|((provider, model), target)| (source_key(provider, model), target.trim()))
            .collect();
        let excluded: BTreeSet<_> = input
            .excluded
            .iter()
            .map(|(provider, model)| source_key(provider, model))
            .collect();
        // `ModelMetadataStore.get_context_window`: the normalized identity, matched exactly.
        let resolved = |model: &str| {
            input
                .registry_context
                .get(metadata_identity(model))
                .is_some_and(|limit| *limit > 0)
        };
        for candidate in &input.models {
            if casefold(candidate.provider.trim()).starts_with(LOCAL_NAMESPACE) {
                continue;
            }
            let key = source_key(&candidate.provider, &candidate.model);
            if excluded.contains(&key)
                || candidate.context_length.is_some_and(|length| length > 0)
                || resolved(&candidate.model)
            {
                continue;
            }
            if let Some(&target) = aliases.get(&key) {
                if resolved(target) {
                    continue;
                }
                missing_targets
                    .entry(candidate.provider.clone())
                    .or_default()
                    .insert(format!("{} -> {target}", candidate.model));
            }
            unresolved
                .entry(candidate.provider.clone())
                .or_default()
                .insert(candidate.model.clone());
        }
        let mut prior = self
            .prior
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut notices = Vec::new();
        let providers: BTreeSet<_> = unresolved.keys().chain(prior.unresolved.keys()).collect();
        for provider in providers {
            let empty = BTreeSet::new();
            let current = unresolved.get(provider).unwrap_or(&empty);
            if prior.unresolved.get(provider).unwrap_or(&empty) == current {
                continue;
            }
            if current.is_empty() {
                tracing::info!("Provider {provider} context metadata coverage recovered");
                notices.push(Notice::CoverageRecovered);
            } else {
                let (sample, omitted) = bounded(current);
                tracing::info!(
                    "Provider {provider} has {} models without context metadata: {}{}",
                    current.len(),
                    sample.join(", "),
                    suffix(omitted)
                );
                notices.push(Notice::Unresolved {
                    count: current.len(),
                    sample,
                    omitted,
                });
            }
        }
        let providers: BTreeSet<_> = missing_targets
            .keys()
            .chain(prior.missing_targets.keys())
            .collect();
        for provider in providers {
            let empty = BTreeSet::new();
            let current = missing_targets.get(provider).unwrap_or(&empty);
            if prior.missing_targets.get(provider).unwrap_or(&empty) == current {
                continue;
            }
            if current.is_empty() {
                tracing::info!("Provider {provider} model metadata alias targets recovered");
                notices.push(Notice::AliasTargetsRecovered);
            } else {
                let (sample, omitted) = bounded(current);
                tracing::warn!(
                    "Provider {provider} has {} configured alias targets missing from model_metadata: {}{}",
                    current.len(),
                    sample.join(", "),
                    suffix(omitted)
                );
                notices.push(Notice::MissingTargets {
                    count: current.len(),
                    sample,
                    omitted,
                });
            }
        }
        prior.unresolved = unresolved;
        prior.missing_targets = missing_targets;
        notices
    }
}

fn suffix(omitted: usize) -> String {
    if omitted == 0 {
        String::new()
    } else {
        format!("; {omitted} omitted")
    }
}

#[derive(Debug)]
pub struct AuditFailure;

impl From<TransactionError> for AuditFailure {
    fn from(_: TransactionError) -> Self {
        Self
    }
}

pub trait CoverageAudit: Send + Sync {
    fn audit(&self) -> BoxFut<'_, Result<(), AuditFailure>>;
}

/// The active configuration at the moment of one audit.
pub type ConfigSource = Arc<dyn Fn() -> Arc<AiConfigSnapshot> + Send + Sync>;

/// `ModelMetadataCoverageAuditor` over the committed store: capture the configuration, read
/// the snapshot, and report changed sets, all in one auditor's order.
pub struct StoreCoverageAudit {
    pool: Arc<Pool>,
    config: ConfigSource,
    machine_id: String,
    auditor: Arc<CoverageAuditor>,
}

impl StoreCoverageAudit {
    pub fn new(
        pool: Arc<Pool>,
        config: ConfigSource,
        machine_id: String,
        auditor: Arc<CoverageAuditor>,
    ) -> Self {
        Self {
            pool,
            config,
            machine_id,
            auditor,
        }
    }
}

impl CoverageAudit for StoreCoverageAudit {
    fn audit(&self) -> BoxFut<'_, Result<(), AuditFailure>> {
        Box::pin(async move {
            let _order = self.auditor.order.lock().await;
            let config = (self.config)();
            audit_snapshot(&self.pool, &config, &self.machine_id, &self.auditor)
                .await
                .map(drop)
        })
    }
}

/// One audit of the committed store against `config`, in `auditor`'s order.
pub async fn audit_store(
    pool: &Pool,
    config: &AiConfigSnapshot,
    machine_id: &str,
    auditor: &CoverageAuditor,
) -> Result<Vec<Notice>, AuditFailure> {
    let _order = auditor.order.lock().await;
    audit_snapshot(pool, config, machine_id, auditor).await
}

/// Read supported providers' models and positive metadata from one repeatable-read snapshot
/// (`ProviderCapabilityStore.get_all_snapshots` keeps only registry providers and local
/// namespaces, `store.py:30-33`), then audit them.
async fn audit_snapshot(
    pool: &Pool,
    config: &AiConfigSnapshot,
    machine_id: &str,
    auditor: &CoverageAuditor,
) -> Result<Vec<Notice>, AuditFailure> {
    let excluded = local_exclusions(config, machine_id)?;
    let (models, registry_context) = pool
        .read_snapshot(async |tx| {
            let mut models = Vec::new();
            for row in tx
                .query(
                    "SELECT provider, canonical_model, context_length \
                     FROM provider_model_capabilities",
                    &[],
                )
                .await?
            {
                let provider: String = row.try_get(0).map_err(|_| AuditFailure)?;
                if CLI_PROVIDERS.iter().any(|(known, _)| *known == provider) {
                    models.push(Candidate {
                        provider,
                        model: row.try_get(1).map_err(|_| AuditFailure)?,
                        context_length: row.try_get(2).map_err(|_| AuditFailure)?,
                    });
                }
            }
            let mut metadata = BTreeMap::new();
            for row in tx
                .query(
                    "SELECT model, context_length FROM model_metadata WHERE context_length > 0",
                    &[],
                )
                .await?
            {
                metadata.insert(
                    row.try_get::<_, String>(0).map_err(|_| AuditFailure)?,
                    row.try_get::<_, i32>(1).map_err(|_| AuditFailure)?,
                );
            }
            Ok::<_, AuditFailure>((models, metadata))
        })
        .await?;
    Ok(auditor.audit(&CoverageInput {
        models,
        registry_context,
        aliases: config.model_metadata_aliases(),
        excluded,
    }))
}

/// `_local_model_metadata_exclusions` over `configured_local_routes`: each configured endpoint
/// and each CLI feature candidate routed through one, when its route host is local. Host CLI
/// settings files and environment routes are not read.
fn local_exclusions(
    config: &AiConfigSnapshot,
    machine_id: &str,
) -> Result<BTreeSet<ModelIdentity>, AuditFailure> {
    let endpoints = config.generation_endpoints();
    let local = |name: &str, model: &str| {
        endpoints
            .get(name)
            .and_then(|endpoint| {
                LocalContextRoute::from_endpoint(machine_id, name, endpoint, model, None, None)
            })
            .is_some_and(|route| route.is_local)
    };
    let mut excluded = BTreeSet::new();
    for (name, endpoint) in &endpoints {
        if local(name, &endpoint.model) {
            excluded.insert(source_key(&format!("endpoint:{name}"), &endpoint.model));
        }
    }
    for candidate in config.feature_candidates() {
        let Some((provider, model)) = candidate.split_once('/') else {
            continue;
        };
        let provider = provider.trim();
        if !ENDPOINT_CLIS.contains(&provider) {
            continue;
        }
        let Some((name, selected)) =
            parse_endpoint_model_selector(model.trim()).map_err(|_| AuditFailure)?
        else {
            continue;
        };
        let Some(endpoint) = endpoints.get(&name) else {
            continue;
        };
        let model = selected.unwrap_or_else(|| endpoint.model.clone());
        if local(&name, &model) {
            excluded.insert(source_key(provider, &model));
        }
    }
    Ok(excluded)
}
