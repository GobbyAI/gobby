//! Session detail projection, ported from Python's `routes/sessions/lifecycle.py`
//! `sessions_get` and `sessions/context_usage.py`.

use std::collections::{BTreeMap, HashSet};

use chrono::DateTime;
use gobby_core::admission::py_strip;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{Pool, RowError, Transaction, TransactionError};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::model::{HttpSession, McpSession, SessionActivity, SessionRow, TaskRefs};
use crate::owner::{DetailOwners, internal};
use crate::ports::ProjectScope;
use crate::store::session_row;

/// The configured context windows by model substring, in configured order: the first
/// match wins, so a map that sorts its keys cannot hold them.
#[derive(Default)]
pub struct ContextOverrides<'a> {
    pub server: Overrides<'a>,
    /// Read only when there is no `server` configuration.
    pub services: Overrides<'a>,
}

/// Keep `row`'s parent for a caller confined to `project` only when that parent is a
/// session in `project`; otherwise the row names no parent.
pub(crate) async fn confine_parent(
    tx: &Transaction<'_>,
    row: &mut SessionRow,
    project: Uuid,
) -> Result<(), TransactionError> {
    if let Some(parent) = row.parent_session_id {
        let held = tx
            .query_opt(
                "SELECT 1 FROM sessions WHERE id = $1 AND project_id = $2",
                &[&parent, &project],
            )
            .await?;
        row.parent_session_id = held.map(|_| parent);
    }
    Ok(())
}

/// One session with its task refs, effective context window and activity counts. A
/// confined caller finds no session outside its project, and no foreign parent on the
/// one it finds.
pub async fn session_detail(
    pool: &Pool,
    session_id: Uuid,
    scope: ProjectScope,
    overrides: ContextOverrides<'_>,
    owners: &DetailOwners<'_>,
) -> Result<Option<HttpSession>, DomainError> {
    let found = pool
        .transaction(None, async |tx| {
            let Some(mut row) = session_row(tx, session_id).await? else {
                return Ok(None);
            };
            if let ProjectScope::Confined(project) = scope {
                if row.project_id != project {
                    return Ok(None);
                }
                confine_parent(tx, &mut row, project).await?;
            }
            Ok(Some(row))
        })
        .await
        .map_err(|error: TransactionError| internal("session read", error))?;
    let Some(row) = found else {
        return Ok(None);
    };
    let task_refs = owners
        .tasks
        .task_refs_by_session(&[row.id], scope)
        .await
        .map_err(|error| internal("session task refs read", error))?
        .remove(&row.id)
        .unwrap_or_else(TaskRefs::none);
    let variables = variables(&row, owners).await?;
    let overrides = overrides.server.or(overrides.services);
    let mut session = McpSession::from_row(&row, task_refs);
    session.context_window = effective_window(pool, &row, &variables, overrides).await;
    let activity = SessionActivity {
        tasks_closed: counted(
            "closed task",
            owners.tasks.closed_task_count(row.id, scope).await,
        ),
        memories_created: counted(
            "memory",
            owners.memory.memories_created(row.id, scope).await,
        ),
        skills_used: counted("skill", owners.skills.skills_used(row.id, scope).await),
        commit_count: counted("commit", owners.commits.commit_count(&row, scope).await),
    };
    Ok(Some(HttpSession {
        session,
        status_line: None,
        project_name: Some(row.project_name),
        worktree_id: None,
        acp: None,
        is_resumable: None,
        resume_blocked_reason: None,
        activity: Some(activity),
    }))
}

/// A count its owner could not answer is zero, and the others still answer.
fn counted(name: &'static str, count: Result<i64, DomainError>) -> i64 {
    count.unwrap_or_else(|error| {
        tracing::warn!(%error, "session {name} count failed");
        0
    })
}

/// Stored variables over their definition defaults. A failure an owner classifies, as an
/// unavailable hub or a malformed payload, reads as no variables. An `Internal` one is
/// unexpected and fails the read.
async fn variables(
    row: &SessionRow,
    owners: &DetailOwners<'_>,
) -> Result<Map<String, Value>, DomainError> {
    let read = async {
        let mut variables = owners.variable_defaults.defaults(row).await?;
        variables.extend(owners.variables.stored_variables(row.id).await?);
        Ok::<_, DomainError>(variables)
    };
    match read.await {
        Err(error) if error.class() == DomainErrorClass::Internal => {
            Err(internal("session variables read", error))
        }
        Err(error) => {
            tracing::debug!(%error, "session variables read failed");
            Ok(Map::new())
        }
        read => read,
    }
}

type Overrides<'a> = Option<&'a [(String, i32)]>;

/// Python's `effective_context_window_for_session`. Its provider catalog and model
/// registry lookup, between the configured override and the stored window, has no
/// Rust owner yet, so this read stays dormant.
async fn effective_window(
    pool: &Pool,
    row: &SessionRow,
    variables: &Map<String, Value>,
    overrides: Overrides<'_>,
) -> Option<i32> {
    if row.is_local {
        return local_window(row, variables, overrides);
    }
    if let Some(window) = variable_window(variables) {
        return Some(window);
    }
    if let Some(window) = event_window(pool, row.id).await {
        return Some(window);
    }
    reported_window(row)
        .or_else(|| configured_window(row, session_model(row, variables)?, overrides))
        .or(row.context_window.filter(|window| *window > 0))
}

fn variable_window(variables: &Map<String, Value>) -> Option<i32> {
    [
        "context_window",
        "model_context_window",
        "modelContextWindow",
    ]
    .iter()
    .find_map(|name| positive_int(variables.get(*name)?))
}

/// The newest positive window among the session's last 20 token events.
async fn event_window(pool: &Pool, session_id: Uuid) -> Option<i32> {
    let read = pool
        .transaction(None, async |tx| {
            let row = tx
                .query_opt(
                    "SELECT context_window FROM (
                         SELECT context_window, event_at, id FROM token_events
                         WHERE session_id = $1 ORDER BY event_at DESC, id DESC LIMIT 20
                     ) recent
                     WHERE context_window > 0 ORDER BY event_at DESC, id DESC LIMIT 1",
                    &[&session_id],
                )
                .await?;
            let window = row.map(|row| row.try_get(0)).transpose();
            Ok(window.map_err(RowError::from)?)
        })
        .await;
    read.unwrap_or_else(|error: TransactionError| {
        tracing::warn!(%error, "token event context window read failed");
        None
    })
}

fn reported_window(row: &SessionRow) -> Option<i32> {
    row.context_window
        .filter(|window| *window > 0 && row.context_usage_confidence.as_deref() == Some("reported"))
}

/// Python's `_coerce_positive_int`, held to the width the store and the reply use.
pub(crate) fn positive_int(value: &Value) -> Option<i32> {
    let number = match value {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|number| number as i64)),
        Value::String(text) => py_int(text),
        _ => None,
    };
    number
        .and_then(|number| i32::try_from(number).ok())
        .filter(|number| *number > 0)
}

/// Python's `int(text)` over ASCII digits: surrounding space, a sign and single
/// underscores between digits. A number beyond `i64` saturates.
pub(crate) fn py_int(text: &str) -> Option<i64> {
    let text = py_strip(text);
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    let grouped = digits
        .split('_')
        .all(|group| !group.is_empty() && group.bytes().all(|b| b.is_ascii_digit()));
    let beyond = if text.starts_with('-') {
        i64::MIN
    } else {
        i64::MAX
    };
    grouped.then(|| text.replace('_', "").parse().unwrap_or(beyond))
}

/// The model a session runs: a variable naming one, or the stored model.
fn session_model<'a>(row: &'a SessionRow, variables: &'a Map<String, Value>) -> Option<&'a str> {
    ["model", "model_id", "modelId"]
        .iter()
        .filter_map(|name| variables.get(*name)?.as_str())
        .chain(row.model.as_deref())
        .map(py_strip)
        .find(|model| !model.is_empty())
}

/// The configured window of `model`, or of the family an AGY label names.
fn configured_window(row: &SessionRow, model: &str, overrides: Overrides<'_>) -> Option<i32> {
    let window = marked_override(model, overrides);
    if window.is_some() || py_strip(&row.source).to_lowercase() != "agy" {
        return window;
    }
    let family = agy_family(model);
    if family.starts_with("gemini-") || family.starts_with("claude-") {
        return marked_override(&family, overrides);
    }
    family.starts_with("gpt-oss-").then_some(131_072)
}

/// The first override whose key is part of `model`.
fn model_override(model: &str, overrides: Overrides<'_>) -> Option<i32> {
    let model = model.to_lowercase();
    overrides?
        .iter()
        .find(|(key, window)| !key.is_empty() && *window > 0 && model.contains(&key.to_lowercase()))
        .map(|(_, window)| *window)
}

/// The override, raised to one million for a model named with a long-context marker.
fn marked_override(model: &str, overrides: Overrides<'_>) -> Option<i32> {
    let window = model_override(model, overrides)?;
    Some(match long_context_marker(model) {
        Some(_) => window.max(1_000_000),
        None => window,
    })
}

/// Where a trailing `[1m]`, `[context-1m]`, `-1m` or `-context-1m` begins.
pub(crate) fn long_context_marker(model: &str) -> Option<usize> {
    let model = model.to_ascii_lowercase();
    if let Some(head) = model.strip_suffix("1m]") {
        let head = ["context-", "context_", "context"]
            .iter()
            .find_map(|word| head.strip_suffix(word))
            .unwrap_or(head);
        return head.strip_suffix('[').map(str::len);
    }
    let head = model.strip_suffix("1m")?;
    ["context-", "context_"]
        .iter()
        .find_map(|word| head.strip_suffix(word)?.strip_suffix(['-', '_']))
        .or_else(|| head.strip_suffix(['-', '_']))
        .map(str::len)
}

/// Python's `normalize_model_lookup_id`: no provider prefix and no long-context marker.
pub(crate) fn lookup_id(model: &str) -> String {
    const PROVIDERS: [&str; 12] = [
        "agy",
        "anthropic",
        "claude",
        "codex",
        "droid",
        "openai",
        "google",
        "grok",
        "qwen",
        "z-ai",
        "moonshotai",
        "minimax",
    ];
    let mut model = py_strip(model);
    if let Some((provider, rest)) = model.split_once('/')
        && PROVIDERS.contains(&provider.to_lowercase().as_str())
    {
        model = py_strip(rest);
    }
    let bare = long_context_marker(model).map(|at| py_strip(&model[..at]));
    bare.filter(|bare| !bare.is_empty())
        .unwrap_or(model)
        .to_lowercase()
}

/// Python's `_normalize_agy_model_lookup_id`: `Gemini 3 Pro (High)` is `gemini-3-pro`.
pub(crate) fn agy_family(label: &str) -> String {
    let mut model = py_strip(label);
    if let Some(inner) = model.strip_suffix(')') {
        let start = inner.rfind(')').map_or(0, |at| at + 1);
        if let Some(open) = inner[start..].find('(') {
            model = py_strip(&inner[..start + open]);
        }
    }
    lookup_id(model)
        .split(|c: char| !matches!(c, 'a'..='z' | '0'..='9' | '.'))
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

/// Python's `_local_context_window_for_session`: the limit a local endpoint was
/// observed to serve, which variables, the reported window and an override only lower.
fn local_window(
    row: &SessionRow,
    variables: &Map<String, Value>,
    overrides: Overrides<'_>,
) -> Option<i32> {
    let route = LocalRoute::read(variables.get("_local_context_route")?)?;
    let observation = Observation::read(variables.get("_local_context_observation")?)?;
    let matched = route.matches(&observation) && route.serves(row, session_model(row, variables)?);
    let limit = observation.effective_limit.filter(|_| matched)?;
    let caps = [
        variable_window(variables),
        reported_window(row),
        model_override(&route.model_id, overrides),
    ];
    caps.into_iter().flatten().chain([limit]).min()
}

/// `value` as a `T`, when it is an object of exactly `fields`.
fn exact<T: DeserializeOwned>(value: &Value, fields: &[&str]) -> Option<T> {
    let object = value.as_object()?;
    let exact = object.len() == fields.len() && fields.iter().all(|key| object.contains_key(*key));
    exact.then(|| T::deserialize(value).ok()).flatten()
}

fn named(value: &str) -> bool {
    !py_strip(value).is_empty()
}

/// An absent identity is valid, a blank one is not.
fn unset_or_named(value: Option<&String>) -> bool {
    value.is_none_or(|value| named(value))
}

#[derive(Deserialize)]
enum Protocol {
    #[serde(
        rename = "openai-compatible",
        alias = "lmstudio",
        alias = "ollama",
        alias = "vllm"
    )]
    Known,
}

/// Python's `LocalContextRoute` as a session variable stores it.
#[derive(Deserialize)]
struct LocalRoute {
    machine_id: String,
    endpoint_id: String,
    configuration_fingerprint: String,
    provider: String,
    #[serde(rename = "protocol")]
    _protocol: Protocol,
    model_id: String,
    instance_id: Option<String>,
    api_base: String,
    is_local: bool,
}

impl LocalRoute {
    fn read(value: &Value) -> Option<Self> {
        const FIELDS: [&str; 9] = [
            "machine_id",
            "endpoint_id",
            "configuration_fingerprint",
            "provider",
            "protocol",
            "model_id",
            "instance_id",
            "api_base",
            "is_local",
        ];
        let route: Self = exact(value, &FIELDS)?;
        let identities = [
            &route.machine_id,
            &route.endpoint_id,
            &route.configuration_fingerprint,
            &route.provider,
            &route.model_id,
            &route.api_base,
        ];
        let valid = identities.iter().all(|value| named(value))
            && unset_or_named(route.instance_id.as_ref());
        valid.then_some(route)
    }

    fn matches(&self, observation: &Observation) -> bool {
        observation.machine_id == self.machine_id
            && observation.endpoint_id == self.endpoint_id
            && observation.configuration_fingerprint == self.configuration_fingerprint
            && observation.model_id == self.model_id
            && observation.instance_id == self.instance_id
    }

    /// Whether this is the local endpoint `model` selects on the session's machine:
    /// `endpoint:<name>`, `endpoint:<name>/<model>` or the bare model.
    fn serves(&self, row: &SessionRow, model: &str) -> bool {
        if !self.is_local || self.machine_id != row.machine_id.to_string() {
            return false;
        }
        let Some(selector) = model.strip_prefix("endpoint:") else {
            return !model.starts_with("local:") && model == self.model_id;
        };
        let (name, selected) = match py_strip(selector).split_once('/') {
            Some((name, selected)) => (name, Some(py_strip(selected))),
            None => (selector, None),
        };
        let name = py_strip(name);
        !name.is_empty()
            && self.endpoint_id.strip_prefix("endpoint:") == Some(name)
            && selected.is_none_or(|selected| selected == self.model_id)
    }
}

/// Python's `ContextDiagnostic`. All but a limit conflict void the evidence.
#[derive(Deserialize, PartialEq)]
enum Diagnostic {
    #[serde(rename = "context_limit_conflict")]
    LimitConflict,
    #[serde(
        rename = "context_canonical_unknown",
        alias = "context_runtime_unknown",
        alias = "context_instance_missing",
        alias = "context_identity_conflict",
        alias = "context_invalid_metadata",
        alias = "context_endpoint_unavailable",
        alias = "context_model_not_found",
        alias = "context_refresh_superseded",
        alias = "context_not_local"
    )]
    Fatal,
}

/// Python's `LocalContextInstance`.
#[derive(Deserialize)]
struct Instance {
    model_id: String,
    instance_id: Option<String>,
    digest: Option<String>,
    canonical_limit: Option<i32>,
    runtime_limit: Option<i32>,
    provenance: BTreeMap<String, String>,
    diagnostics: Vec<Diagnostic>,
}

impl Instance {
    fn read(value: &Value) -> Option<Self> {
        const FIELDS: [&str; 7] = [
            "model_id",
            "instance_id",
            "digest",
            "canonical_limit",
            "runtime_limit",
            "provenance",
            "diagnostics",
        ];
        let instance: Self = exact(value, &FIELDS)?;
        let valid = named(&instance.model_id)
            && unset_or_named(instance.instance_id.as_ref())
            && unset_or_named(instance.digest.as_ref())
            && positive_or_unset([instance.canonical_limit, instance.runtime_limit])
            && sourced(&instance.provenance);
        valid.then_some(instance)
    }
}

/// Python's `LocalContextObservation`.
#[derive(Deserialize)]
struct Observation {
    machine_id: String,
    endpoint_id: String,
    configuration_fingerprint: String,
    provider: String,
    model_id: String,
    instance_id: Option<String>,
    digest: Option<String>,
    canonical_limit: Option<i32>,
    runtime_limit: Option<i32>,
    effective_limit: Option<i32>,
    observed_at: String,
    provenance: BTreeMap<String, String>,
    diagnostics: Vec<Diagnostic>,
    instances: Vec<Value>,
}

impl Observation {
    /// Evidence whose stored limits are the ones its instances prove.
    fn read(value: &Value) -> Option<Self> {
        const FIELDS: [&str; 14] = [
            "machine_id",
            "endpoint_id",
            "configuration_fingerprint",
            "provider",
            "model_id",
            "instance_id",
            "digest",
            "canonical_limit",
            "runtime_limit",
            "effective_limit",
            "observed_at",
            "provenance",
            "diagnostics",
            "instances",
        ];
        let seen: Self = exact(value, &FIELDS)?;
        let identities = [
            &seen.machine_id,
            &seen.endpoint_id,
            &seen.configuration_fingerprint,
            &seen.provider,
            &seen.model_id,
        ];
        let limits = [
            seen.canonical_limit,
            seen.runtime_limit,
            seen.effective_limit,
        ];
        let valid = identities.iter().all(|value| named(value))
            && unset_or_named(seen.instance_id.as_ref())
            && unset_or_named(seen.digest.as_ref())
            && positive_or_unset(limits)
            && sourced(&seen.provenance)
            && DateTime::parse_from_rfc3339(&seen.observed_at).is_ok();
        let instances: Vec<_> = seen
            .instances
            .iter()
            .map(Instance::read)
            .collect::<Option<_>>()?;
        let proved = seen.limits(&instances);
        (valid && proved == (seen.runtime_limit, seen.effective_limit)).then_some(seen)
    }

    /// Python's `_calculate`: the runtime limit every eligible instance meets, and the
    /// lowest limit of any kind when nothing voids the evidence.
    fn limits(&self, instances: &[Instance]) -> (Option<i32>, Option<i32>) {
        let eligible: Vec<_> = instances
            .iter()
            .filter(|instance| {
                self.instance_id.is_none() || instance.instance_id == self.instance_id
            })
            .collect();
        let runtimes: Option<Vec<_>> = eligible
            .iter()
            .map(|instance| instance.runtime_limit)
            .collect();
        let runtime = runtimes.and_then(|runtimes| runtimes.into_iter().min());
        let digests: HashSet<_> = eligible
            .iter()
            .filter_map(|instance| instance.digest.as_ref())
            .chain(&self.digest)
            .collect();
        let provider = py_strip(&self.provider).to_lowercase();
        let reports_canonical = matches!(provider.as_str(), "lmstudio" | "ollama");
        let sound = digests.len() <= 1
            && !self.diagnostics.contains(&Diagnostic::Fatal)
            && eligible.iter().all(|instance| {
                instance.model_id == self.model_id
                    && !instance.diagnostics.contains(&Diagnostic::Fatal)
                    && (!reports_canonical
                        || instance.canonical_limit.or(self.canonical_limit).is_some())
            });
        let effective = runtime.filter(|_| sound).map(|runtime| {
            eligible
                .iter()
                .filter_map(|instance| instance.canonical_limit)
                .chain(self.canonical_limit)
                .fold(runtime, i32::min)
        });
        (runtime, effective)
    }
}

fn positive_or_unset<const N: usize>(limits: [Option<i32>; N]) -> bool {
    limits.into_iter().flatten().all(|limit| limit > 0)
}

fn sourced(provenance: &BTreeMap<String, String>) -> bool {
    provenance
        .iter()
        .all(|(field, path)| !field.is_empty() && !path.is_empty())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn configured_windows_match_python() {
        let overrides = [
            ("a-zero".to_owned(), 0),
            ("gemini-3".to_owned(), 5_000),
            ("synthetic".to_owned(), 7_000),
            ("alpha-pro".to_owned(), 200_000),
            ("alpha".to_owned(), 50_000),
        ];
        for (model, expected) in [
            // The configured order decides between overlapping keys.
            ("alpha-pro", Some(200_000)),
            ("alpha-mini", Some(50_000)),
            ("Synthetic-Large", Some(7_000)),
            ("synthetic[1m]", Some(1_000_000)),
            ("synthetic[context_1M]", Some(1_000_000)),
            ("synthetic-context-1m", Some(1_000_000)),
            ("synthetic1m", Some(7_000)),
            ("a-zero", None),
            ("unknown-1m", None),
        ] {
            assert_eq!(
                marked_override(model, Some(&overrides)),
                expected,
                "{model}"
            );
        }
        for (label, family) in [
            ("Gemini 3 Pro (High)", "gemini-3-pro"),
            ("google/GPT-OSS 120B (Medium) ", "gpt-oss-120b"),
            ("other/model (a) (b)", "other-model-a"),
            ("claude-synthetic-4.8[1m]", "claude-synthetic-4.8"),
        ] {
            assert_eq!(agy_family(label), family, "{label}");
        }
    }

    #[test]
    fn variable_windows_match_python() {
        for (value, expected) in [
            (json!(12), Some(12)),
            (json!(12.9), Some(12)),
            (json!(" +1_2 "), Some(12)),
            (json!("1__2"), None),
            (json!("12.0"), None),
            (json!(true), None),
            (json!(0), None),
            (json!(-4), None),
            (json!(null), None),
        ] {
            assert_eq!(positive_int(&value), expected, "{value}");
        }
    }

    #[test]
    fn observation_limits_are_derived_from_instances() {
        let instance = |runtime: Value| {
            json!({
                "model_id": "m", "instance_id": null, "digest": null, "canonical_limit": 9_000,
                "runtime_limit": runtime, "provenance": {}, "diagnostics": [],
            })
        };
        let sound = json!({
            "machine_id": "machine", "endpoint_id": "endpoint:e", "configuration_fingerprint": "f",
            "provider": "ollama", "model_id": "m", "instance_id": null, "digest": null,
            "canonical_limit": null, "runtime_limit": 4_000, "effective_limit": 4_000,
            "observed_at": "2026-11-01T12:00:00+00:00", "provenance": {},
            "diagnostics": ["context_limit_conflict"],
            "instances": [instance(json!(4_000)), instance(json!(6_000))],
        });
        assert!(Observation::read(&sound).is_some());
        for (field, value) in [
            ("effective_limit", json!(8_000)),
            ("runtime_limit", json!(6_000)),
            ("diagnostics", json!(["context_model_not_found"])),
            ("diagnostics", json!(["unheard_of"])),
            ("instances", json!([])),
            (
                "instances",
                json!([instance(json!(4_000)), instance(json!(null))]),
            ),
            ("model_id", json!("other")),
            ("observed_at", json!("2026-11-01T12:00:00")),
            ("extra", json!(1)),
        ] {
            let mut forged = sound.clone();
            forged[field] = value.clone();
            assert!(Observation::read(&forged).is_none(), "{field} = {value}");
        }
        let mut short = sound;
        short.as_object_mut().expect("observation").remove("digest");
        assert!(
            Observation::read(&short).is_none(),
            "missing nullable field"
        );
    }
}
