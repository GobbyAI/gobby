//! Complete-candidate config validation: `ConfigRepository.runtime_candidate` and
//! `ConfigMutations._validate_candidate`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use gobby_core::agent_build::{AGENT_BUILD_ROOT_KEY, validate_build_root};
use gobby_core::config::embedding_keys;
use gobby_core::config::hook_inbox::{
    AUDIT_INNER_KEY, AUDIT_MARGIN_KEY, BarrierTiming, audit_drain_bound, audit_inner_timeout,
};
use regex::Regex;

use super::interpret::{self, Refusal};
use super::messages::{self, LineError, Loc};
use super::{BorrowedResolved, Carrier, ValueError, carrier, validate_value_in};
use crate::json::Json;
use crate::pystr::{lower, repr};
use crate::secret_write::{SecretWriteError, normalize_secret_name};

#[cfg(test)]
#[path = "plan_file_limit_tests.rs"]
mod plan_file_limit_tests;

/// What a stored secret reference starts with; the secret's name follows.
pub(crate) const REFERENCE: &str = "$secret:";
const COMPOSER_INTERVAL: &str = "terminal_host.composer_ledger_save_interval_seconds";

/// The secret a stored reference resolved to. No `Debug`: it holds plaintext.
#[derive(Clone)]
pub struct Binding {
    pub reference: String,
    pub plaintext: Option<String>,
}

/// The stored overrides in key order, with the bindings of their secret references.
pub struct StoredConfig {
    pub overrides: Vec<(String, Json)>,
    pub bindings: BTreeMap<String, Binding>,
}

impl StoredConfig {
    /// The stored override of `key`.
    pub(crate) fn value(&self, key: &str) -> Option<&Json> {
        self.overrides
            .iter()
            .find_map(|(name, value)| (name == key).then_some(value))
    }
}

/// A new plaintext for a reference key, under `name` or the key's canonical name.
#[derive(Clone)]
pub struct SecretUpdate {
    pub plaintext: String,
    pub name: Option<String>,
    pub category: String,
    /// The stored secret's description; without one, a text that names the key.
    pub description: Option<String>,
}

/// One config mutation's requested changes, in request order.
#[derive(Clone)]
pub struct ConfigPatch {
    pub values: Vec<(String, Json)>,
    pub unset: BTreeSet<String>,
    pub secrets: Vec<(String, SecretUpdate)>,
}

impl ConfigPatch {
    /// Every key the patch names.
    pub(crate) fn keys(&self) -> impl Iterator<Item = &String> {
        self.values
            .iter()
            .map(|(key, _)| key)
            .chain(self.secrets.iter().map(|(key, _)| key))
            .chain(&self.unset)
    }
}

/// What an accepted mutation stores.
#[derive(Debug)]
pub struct Accepted {
    pub values: Vec<(String, Json)>,
    pub references: BTreeMap<String, String>,
}

/// Why a mutation is refused.
#[derive(Debug, thiserror::Error)]
pub enum CandidateError {
    /// Python's `ConfigValidationError`.
    #[error("{message}")]
    Invalid {
        message: String,
        key: Option<String>,
    },
    /// The stored config, not the request, cannot be assembled or judged.
    #[error("{0}")]
    Internal(String),
    /// A stored secret the patch names cannot be read.
    #[error(transparent)]
    Secret(#[from] SecretWriteError),
}

/// Why stored values give no config.
#[derive(Debug, thiserror::Error)]
pub enum TreeError {
    /// `ConfigMutations._validation_detail` of the validation error.
    #[error("{0}")]
    Invalid(String),
    /// Python's `ConfigRepositoryError`.
    #[error("{0}")]
    Integrity(String),
    #[error("the config reaches validator functions not ported yet: {0}")]
    Unported(String),
}

/// The validated config of `stored`.
pub fn desired_config(stored: &StoredConfig) -> Result<Json, TreeError> {
    config(&stored.overrides, &stored.bindings)
}

/// The validated config of `values` alone, with no secret bindings.
pub fn document_candidate(values: &[(String, Json)]) -> Result<Json, TreeError> {
    config(values, &BTreeMap::new())
}

/// One validation error of a candidate: its dotted `DaemonConfig` location, empty for a
/// root error, and its message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocatedError {
    pub loc: String,
    pub message: String,
}

/// [`TreeError`] with each validation error kept apart instead of joined.
#[derive(Debug)]
pub enum LocatedTreeError {
    Invalid(Vec<LocatedError>),
    Integrity(String),
    Unported(String),
}

/// [`document_candidate`], with each validation error kept apart.
pub fn document_candidate_located(values: &[(String, Json)]) -> Result<Json, LocatedTreeError> {
    checked(values, &BTreeMap::new()).map_err(|failure| match failure {
        Failure::Integrity(message) => LocatedTreeError::Integrity(message),
        Failure::Invalid(errors) => LocatedTreeError::Invalid(
            messages::located(&errors)
                .into_iter()
                .map(|(loc, message)| LocatedError { loc, message })
                .collect(),
        ),
        Failure::Unported(functions) => LocatedTreeError::Unported(join(functions)),
    })
}

fn config(
    values: &[(String, Json)],
    bindings: &BTreeMap<String, Binding>,
) -> Result<Json, TreeError> {
    checked(values, bindings).map_err(|failure| match failure {
        Failure::Integrity(message) => TreeError::Integrity(message),
        Failure::Invalid(errors) => TreeError::Invalid(messages::detail(&errors)),
        Failure::Unported(functions) => TreeError::Unported(join(functions)),
    })
}

enum Failure {
    Integrity(String),
    Invalid(Vec<LineError>),
    Unported(BTreeSet<String>),
}

fn checked(
    values: &[(String, Json)],
    bindings: &BTreeMap<String, Binding>,
) -> Result<Json, Failure> {
    let registry = carrier();
    let tree = assemble(registry, values, bindings)
        .map_err(|failure| Failure::Integrity(failure.text()))?;
    validate_tree(registry, &tree).map_err(|refusal| match refusal {
        Refusal::Invalid(errors) => Failure::Invalid(errors),
        Refusal::Unported(functions) => Failure::Unported(functions),
    })
}

fn validate_tree(registry: &Carrier, tree: &Json) -> Result<Json, Refusal> {
    interpret::validate(&registry.candidate, tree)
}

fn join(functions: BTreeSet<String>) -> String {
    functions.into_iter().collect::<Vec<_>>().join(", ")
}

/// Why the stored values do not assemble into a tree.
enum AssemblyError {
    Integrity(String),
    /// `RegistryError`, a `ValueError` the mutation reports as an invalid candidate.
    Ambiguous(String),
}

impl AssemblyError {
    fn text(self) -> String {
        match self {
            AssemblyError::Integrity(message) | AssemblyError::Ambiguous(message) => message,
        }
    }
}

/// The nested document `runtime_candidate` hands to `DaemonConfig`.
fn assemble(
    registry: &Carrier,
    values: &[(String, Json)],
    bindings: &BTreeMap<String, Binding>,
) -> Result<Json, AssemblyError> {
    let mut tree = Vec::new();
    for (key, value) in values {
        let (spec, matched) = registry.resolve(key).map_err(|error| match error {
            ValueError::UnknownKey(_) => {
                AssemblyError::Integrity(format!("Unknown stored configuration key: {key}"))
            }
            other => AssemblyError::Ambiguous(other.to_string()),
        })?;
        let Some(source_path) = &spec.source_path else {
            continue;
        };
        let value = match value {
            Json::Str(reference)
                if spec.is_reference(&matched) && reference.starts_with(REFERENCE) =>
            {
                bound_plaintext(key, reference, bindings).map_err(AssemblyError::Integrity)?
            }
            other => other.clone(),
        };
        let path: Vec<&str> = source_path
            .split('.')
            .chain(
                spec.placeholders
                    .iter()
                    .filter_map(|name| matched.get(name.as_str()).map(String::as_str)),
            )
            .collect();
        assign(&mut tree, &path, value);
    }
    Ok(Json::Object(tree))
}

fn bound_plaintext(
    key: &str,
    reference: &str,
    bindings: &BTreeMap<String, Binding>,
) -> Result<Json, String> {
    if reference == REFERENCE {
        return Err(format!(
            "Secret configuration key {} has an empty reference",
            repr(key)
        ));
    }
    let binding = bindings.get(key).ok_or_else(|| {
        format!(
            "Missing resolved secret binding for configuration key {}",
            repr(key)
        )
    })?;
    if binding.reference != reference {
        return Err(format!(
            "Secret binding changed during snapshot materialization for {}",
            repr(key)
        ));
    }
    Ok(binding.plaintext.clone().map_or(Json::Null, Json::Str))
}

/// `_assign_path`: a missing or non-object segment becomes a new object.
fn assign(target: &mut Vec<(String, Json)>, path: &[&str], value: Json) {
    let Some((segment, rest)) = path.split_first() else {
        return;
    };
    if rest.is_empty() {
        put(target, segment, value);
        return;
    }
    let index = match target.iter().position(|(name, _)| name == segment) {
        Some(index) => index,
        None => {
            target.push((segment.to_string(), Json::Null));
            target.len() - 1
        }
    };
    let child = &mut target[index].1;
    if !matches!(child, Json::Object(_)) {
        *child = Json::Object(Vec::new());
    }
    if let Json::Object(entries) = child {
        assign(entries, rest, value);
    }
}

/// `dict[key] = value`: an existing key keeps its position.
fn put(entries: &mut Vec<(String, Json)>, key: &str, value: Json) {
    match entries.iter_mut().find(|(name, _)| name == key) {
        Some((_, current)) => *current = value,
        None => entries.push((key.to_string(), value)),
    }
}

/// Applies `patch` to `stored` and validates the whole result. `secrets` holds the read of
/// every stored secret the patch's values may name, by normalized name.
pub fn validate_candidate(
    patch: &ConfigPatch,
    stored: &StoredConfig,
    secrets: BTreeMap<String, Result<String, SecretWriteError>>,
    allow_internal: bool,
) -> Result<Accepted, CandidateError> {
    validate_candidate_in(carrier(), patch, stored, secrets, allow_internal)
}

fn validate_candidate_in(
    registry: &Carrier,
    patch: &ConfigPatch,
    stored: &StoredConfig,
    mut secrets: BTreeMap<String, Result<String, SecretWriteError>>,
    allow_internal: bool,
) -> Result<Accepted, CandidateError> {
    let mut overrides = stored.overrides.clone();
    let mut bindings = stored.bindings.clone();
    let mut accepted = Accepted {
        values: Vec::new(),
        references: BTreeMap::new(),
    };

    for key in &patch.unset {
        resolve(registry, patch, key, allow_internal)?;
        overrides.retain(|(name, _)| name != key);
        bindings.remove(key);
    }
    for (key, value) in &patch.values {
        let (spec, matched) = resolve(registry, patch, key, allow_internal)?;
        let value = validate_value_in(registry, key, value).map_err(|error| match error {
            ValueError::Unported { .. } => CandidateError::Internal(error.to_string()),
            // Python checks this bound on the complete candidate.
            ValueError::Invalid { detail, .. } if key == COMPOSER_INTERVAL => {
                invalid(key, candidate_message(&format!("{key}: {detail}")))
            }
            refused => invalid(key, refused.to_string()),
        })?;
        if key == AGENT_BUILD_ROOT_KEY
            && let Json::Str(root) = &value
        {
            // Refused here, so a bad root never saves and then refuses the next start.
            validate_build_root(Some(root)).map_err(|message| invalid(key, message))?;
        }
        if spec.is_reference(&matched) {
            let (reference, name) = reference_name(key, &value)?;
            if bindings
                .get(key)
                .is_none_or(|binding| binding.reference != reference)
            {
                let name = normalize_secret_name(name);
                let plaintext = secrets.remove(&name).ok_or_else(|| {
                    invalid(
                        key,
                        format!("Secret reference for {} cannot be resolved", repr(key)),
                    )
                })??;
                // Another key may name the same secret.
                secrets.insert(name, Ok(plaintext.clone()));
                bindings.insert(
                    key.clone(),
                    Binding {
                        reference: reference.to_string(),
                        plaintext: Some(plaintext),
                    },
                );
            }
            accepted
                .references
                .insert(key.clone(), reference.to_string());
        }
        if !spec.reference_fields.is_empty() {
            check_structured_references(key, &value, &spec.reference_fields)?;
        }
        put(&mut overrides, key, value.clone());
        put(&mut accepted.values, key, value);
    }
    for (key, update) in &patch.secrets {
        let (spec, matched) = resolve(registry, patch, key, allow_internal)?;
        if !spec.is_reference(&matched) {
            return Err(invalid(
                key,
                format!("Configuration key {} is not a secret", repr(key)),
            ));
        }
        // Without an explicit name the reference is canonical by construction.
        let name = match &update.name {
            Some(name) if !name.is_empty() => name.clone(),
            _ => secret_name(key),
        };
        let reference = format!("{REFERENCE}{name}");
        put(&mut overrides, key, Json::Str(reference.clone()));
        bindings.insert(
            key.clone(),
            Binding {
                reference: reference.clone(),
                plaintext: Some(update.plaintext.clone()),
            },
        );
        accepted.references.insert(key.clone(), reference);
    }

    let tree = assemble(registry, &overrides, &bindings).map_err(|failure| match failure {
        AssemblyError::Integrity(message) => CandidateError::Internal(message),
        AssemblyError::Ambiguous(message) => ambiguous(patch, &message),
    })?;
    match validate_tree(registry, &tree) {
        Ok(_) => {
            let lookup = |key: &str| {
                overrides
                    .iter()
                    .find(|(name, _)| name == key)
                    .map(|(_, value)| match value {
                        Json::Int(digits) => {
                            serde_json::from_str(digits).unwrap_or(serde_json::Value::Null)
                        }
                        Json::Float(value) => serde_json::Value::from(*value),
                        _ => serde_json::Value::Null,
                    })
            };
            BarrierTiming::resolve(lookup).map_err(|message| ambiguous(patch, &message))?;
            audit_drain_bound(
                audit_inner_timeout(lookup(AUDIT_INNER_KEY).as_ref()),
                lookup(AUDIT_MARGIN_KEY).as_ref(),
            )
            .map_err(|message| ambiguous(patch, &message))?;
            Ok(accepted)
        }
        Err(Refusal::Invalid(errors)) => Err(refused_tree(registry, patch, &errors)?),
        Err(Refusal::Unported(functions)) => Err(CandidateError::Internal(
            TreeError::Unported(join(functions)).to_string(),
        )),
    }
}

fn invalid(key: &str, message: String) -> CandidateError {
    CandidateError::Invalid {
        message,
        key: Some(key.to_string()),
    }
}

/// The patch's only changed key, when it changes exactly one.
fn only_changed_key(patch: &ConfigPatch) -> Option<String> {
    let mut keys = patch.keys();
    match (keys.next(), keys.next()) {
        (Some(key), None) => Some(key.clone()),
        _ => None,
    }
}

fn ambiguous(patch: &ConfigPatch, message: &str) -> CandidateError {
    CandidateError::Invalid {
        message: format!("Complete configuration candidate is invalid: {message}"),
        key: only_changed_key(patch),
    }
}

/// `_resolve`, then `_authorize`.
fn resolve<'a>(
    registry: &'a Carrier,
    patch: &ConfigPatch,
    key: &str,
    allow_internal: bool,
) -> Result<BorrowedResolved<'a>, CandidateError> {
    let (spec, matched) = registry.resolve(key).map_err(|error| match error {
        ValueError::UnknownKey(_) => invalid(key, format!("Unknown configuration key: {key}")),
        other => ambiguous(patch, &other.to_string()),
    })?;
    if !allow_internal {
        if spec.visibility == "restricted" {
            return Err(invalid(
                key,
                format!("Configuration key {} is restricted", repr(key)),
            ));
        }
        if spec.activation == "managed" {
            return Err(invalid(
                key,
                format!(
                    "Configuration key {} requires managed activation",
                    repr(key)
                ),
            ));
        }
    }
    Ok((spec, matched))
}

/// `_validate_reference`: the reference and the secret name it holds.
fn reference_name<'a>(key: &str, value: &'a Json) -> Result<(&'a str, &'a str), CandidateError> {
    let Json::Str(reference) = value else {
        return Err(not_a_reference(key));
    };
    match reference.strip_prefix(REFERENCE) {
        None => Err(not_a_reference(key)),
        Some("") => Err(invalid(
            key,
            format!("Secret reference for {} is empty", repr(key)),
        )),
        Some(name) => Ok((reference, name)),
    }
}

fn not_a_reference(key: &str) -> CandidateError {
    invalid(
        key,
        format!(
            "Secret configuration key {} requires a secret update or reference",
            repr(key)
        ),
    )
}

/// `validate_structured_references`.
fn check_structured_references(
    key: &str,
    value: &Json,
    fields: &[String],
) -> Result<(), CandidateError> {
    let Json::Array(items) = value else {
        return Err(invalid(key, format!("{key} must be a list")));
    };
    for (index, item) in items.iter().enumerate() {
        for field in fields {
            let allowed = match super::member(item, field) {
                None | Some(Json::Null) => true,
                Some(Json::Str(text)) => text.is_empty() || is_secret_reference(text),
                Some(_) => false,
            };
            if !allowed {
                return Err(invalid(
                    key,
                    format!(
                        "{key}[{index}].{field} must use a $secret:NAME reference; \
                         plaintext values cannot be persisted"
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// A full match of `\$secret:[A-Za-z_][A-Za-z0-9_]*`.
fn is_secret_reference(text: &str) -> bool {
    text.strip_prefix(REFERENCE).is_some_and(|name| {
        name.starts_with(|first: char| first.is_ascii_alphabetic() || first == '_')
            && name
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || character == '_')
    })
}

/// The refusal for an invalid tree, keyed to the first error that names a registry key.
/// `Err` is the failure Python raises while it looks for that key.
fn refused_tree(
    registry: &Carrier,
    patch: &ConfigPatch,
    errors: &[LineError],
) -> Result<CandidateError, CandidateError> {
    let mut key = None;
    for error in errors {
        let path: Vec<String> = error.loc.iter().map(Loc::to_string).collect();
        let path = path.join(".");
        match registry.resolve(&path) {
            Ok(_) => {
                key = Some(path);
                break;
            }
            Err(ValueError::UnknownKey(_)) => {}
            Err(other) => return Err(CandidateError::Internal(other.to_string())),
        }
    }
    let key = key.or_else(|| only_changed_key(patch));
    let secret = key.as_deref().is_some_and(|key| {
        registry
            .resolve(key)
            .is_ok_and(|(spec, matched)| spec.is_reference(&matched))
    });
    let message = if secret {
        "Secret configuration value is invalid".to_string()
    } else {
        candidate_message(&messages::detail(errors))
    };
    Ok(CandidateError::Invalid { message, key })
}

fn candidate_message(detail: &str) -> String {
    format!("Complete configuration candidate is invalid: {detail}")
}

/// `config_key_to_secret_name`: the canonical secret name of a config key.
pub fn secret_name(key: &str) -> String {
    match key {
        "databases.falkordb.password" => return "falkordb_password".to_string(),
        embedding_keys::AI_API_KEY => return "embeddings_api_key".to_string(),
        _ => {}
    }
    static OUTSIDE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("[^a-z0-9_]+").expect("a literal pattern"));
    let lowered = lower(key);
    let readable = OUTSIDE.replace_all(&lowered, "_");
    let readable = readable.trim_matches('_');
    let digest = openssl::sha::sha256(key.as_bytes());
    let suffix: String = digest[..4]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    // 200 characters in all; the readable part is ASCII, so bytes are characters.
    let limit = 200 - "config_".len() - "_".len() - suffix.len();
    let readable = &readable[..readable.len().min(limit)];
    format!("config_{readable}_{suffix}")
}
