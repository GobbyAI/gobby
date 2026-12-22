use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, OnceLock};

use gobby_core::config::exact_key_default;
use gobby_core::deployment::deployment_token;
use gobby_core::family::{Extensions, FamilyContext};
use gobby_core::json::Json;
use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;
use gobby_runtime::config::active_state;
use gobby_runtime::config_write::{
    ConfigWrite, ConfigWriteError, Snapshot, commit_in, locked_snapshot,
};
use gobby_runtime::invalid_value_body;
use gobby_runtime::pystr::{lower, strip};
use gobby_runtime::secrets::SecretStore;
use gobby_runtime::validation::candidate::ConfigPatch;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

const KEY: &str = "voice.whisper_vocabulary";
const PROMPT: &str = "voice.whisper_prompt";

/// Contribute the dormant native vocabulary descriptors and their config service slot.
pub fn vocabulary_tools(pool: Arc<Pool>, services: &mut Extensions) -> Box<dyn ToolFamily> {
    let vocabulary = Arc::new(Vocabulary {
        pool,
        owner: OnceLock::new(),
    });
    services.insert_shared(Arc::clone(&vocabulary));
    Box::new(VoiceTools(vocabulary))
}

/// Bind the descriptors to the daemon's config deployment before admitting calls.
pub fn bind_vocabulary_config(context: &FamilyContext) {
    if let Some(vocabulary) = context.extension::<Vocabulary>() {
        vocabulary.owner.get_or_init(|| ConfigOwner {
            token: deployment_token(context.home()),
            secrets: SecretStore::new(Arc::clone(&vocabulary.pool), context.home().to_owned()),
        });
    }
}

struct ConfigOwner {
    token: String,
    secrets: SecretStore,
}

struct Vocabulary {
    pool: Arc<Pool>,
    owner: OnceLock<ConfigOwner>,
}

#[derive(Deserialize, JsonSchema)]
struct Terms {
    terms: String,
}

#[derive(Deserialize, JsonSchema)]
struct Empty {}

struct VoiceTools(Arc<Vocabulary>);

impl ToolFamily for VoiceTools {
    fn server(&self) -> ToolServer {
        let add = Arc::clone(&self.0);
        let remove = Arc::clone(&self.0);
        let list = Arc::clone(&self.0);
        let clear = Arc::clone(&self.0);
        ToolServer::new(
            "gobby-voice",
            "Whisper custom vocabulary - add_vocab, remove_vocab, list_vocab, clear_vocab",
            vec![
                ToolDefinition::new(
                    "add_vocab",
                    "Add terms to Whisper STT vocabulary. Comma-separated, deduplicates case-insensitively. Example: add_vocab(terms='Kubernetes, FastAPI')",
                    move |ctx, Terms { terms }| {
                        let add = Arc::clone(&add);
                        async move { add.call(ctx, Operation::Add(terms)).await }
                    },
                ),
                ToolDefinition::new(
                    "remove_vocab",
                    "Remove terms from Whisper STT vocabulary. Comma-separated, case-insensitive matching.",
                    move |ctx, Terms { terms }| {
                        let remove = Arc::clone(&remove);
                        async move { remove.call(ctx, Operation::Remove(terms)).await }
                    },
                ),
                ToolDefinition::new(
                    "list_vocab",
                    "List current Whisper STT vocabulary terms and prompt.",
                    move |ctx, _: Empty| {
                        let list = Arc::clone(&list);
                        async move { list.call(ctx, Operation::List).await }
                    },
                )
                .read_only(true),
                ToolDefinition::new(
                    "clear_vocab",
                    "Clear all Whisper STT vocabulary terms.",
                    move |ctx, _: Empty| {
                        let clear = Arc::clone(&clear);
                        async move { clear.call(ctx, Operation::Clear).await }
                    },
                ),
            ],
        )
    }
}

enum Operation {
    Add(String),
    Remove(String),
    List,
    Clear,
}

enum Edit<'a> {
    Add(Vec<&'a str>),
    Remove(HashSet<String>),
    Clear,
}

impl Vocabulary {
    async fn call(&self, ctx: ToolContext, operation: Operation) -> Result<Value, ToolError> {
        let source = match ctx.caller {
            Some(ToolCaller::ApiKey { .. } | ToolCaller::Browser { .. }) => "user",
            Some(
                ToolCaller::Session { .. }
                | ToolCaller::Agent { .. }
                | ToolCaller::DaemonOwned { .. },
            ) => "agent",
            None => {
                return Err(ToolError::Failed {
                    code: "PERMISSION_DENIED".into(),
                    message: "Vocabulary tools require a verified caller".into(),
                });
            }
        };
        let edit = match &operation {
            Operation::Add(input) => Edit::Add(terms(input).collect()),
            Operation::Remove(input) => Edit::Remove(terms(input).map(lower).collect()),
            Operation::Clear => Edit::Clear,
            Operation::List => return Ok(self.list().await),
        };
        if matches!(&edit, Edit::Add(terms) if terms.is_empty())
            || matches!(&edit, Edit::Remove(terms) if terms.is_empty())
        {
            return Ok(json!({"success": false, "error": "No valid terms provided"}));
        }
        let Some(owner) = self.owner.get() else {
            return Ok(runtime_unavailable());
        };
        let reply = self
            .pool
            .transaction(None, async |tx| {
                let snapshot = locked_snapshot(tx, &owner.secrets).await?;
                let mut vocabulary = desired_vocabulary(&snapshot)?;
                let (reply, changed) = edit.apply(&mut vocabulary);
                if changed {
                    let patch = ConfigPatch {
                        values: vec![(KEY.into(), Json::from(&json!(vocabulary)))],
                        unset: Default::default(),
                        secrets: Vec::new(),
                    };
                    commit_in(
                        tx,
                        &owner.secrets,
                        &ConfigWrite {
                            patch: &patch,
                            expected_revision: snapshot.revision,
                            source,
                            allow_internal: false,
                            namespace: None,
                        },
                    )
                    .await?;
                }
                Ok(reply)
            })
            .await;
        Ok(reply.unwrap_or_else(write_error))
    }

    async fn list(&self) -> Value {
        let Some(owner) = self.owner.get() else {
            return runtime_unavailable();
        };
        let Ok(Some(active)) = active_state(&self.pool, &owner.token).await else {
            return runtime_unavailable();
        };
        let Some(vocabulary) = active
            .document
            .active_values
            .get(KEY)
            .and_then(Value::as_array)
        else {
            return runtime_unavailable();
        };
        let prompt = active.document.active_values.get(PROMPT);
        json!({"vocabulary": vocabulary, "count": vocabulary.len(), "whisper_prompt": prompt})
    }
}

fn terms(input: &str) -> impl Iterator<Item = &str> {
    input.split(',').map(strip).filter(|term| !term.is_empty())
}

impl Edit<'_> {
    fn apply(self, vocabulary: &mut Vec<String>) -> (Value, bool) {
        match self {
            Self::Add(terms) => {
                let mut existing: HashSet<_> = vocabulary.iter().map(|term| lower(term)).collect();
                let added: Vec<_> = terms
                    .iter()
                    .copied()
                    .filter(|term| existing.insert(lower(term)))
                    .collect();
                vocabulary.extend(added.iter().map(|term| (*term).to_owned()));
                (
                    json!({"added": added, "already_existed": terms.len() - added.len(), "total": vocabulary.len()}),
                    !added.is_empty(),
                )
            }
            Self::Remove(terms) => {
                let before = vocabulary.len();
                vocabulary.retain(|term| !terms.contains(&lower(term)));
                let removed = before - vocabulary.len();
                (
                    json!({"removed": removed, "not_found": terms.len() as isize - removed as isize, "total": vocabulary.len()}),
                    removed != 0,
                )
            }
            Self::Clear => {
                let cleared = vocabulary.len();
                vocabulary.clear();
                (json!({"cleared": cleared}), true)
            }
        }
    }
}

fn desired_vocabulary(snapshot: &Snapshot) -> Result<Vec<String>, ConfigWriteError> {
    let invalid = || ConfigWriteError::Internal("Invalid stored vocabulary".into());
    match snapshot.stored.overrides.iter().find(|(key, _)| key == KEY) {
        Some((_, Json::Array(values))) => values
            .iter()
            .map(|value| match value {
                Json::Str(term) => Ok(term.clone()),
                _ => Err(invalid()),
            })
            .collect(),
        Some(_) => Err(invalid()),
        None => exact_key_default(KEY)
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .ok_or_else(invalid),
    }
}

fn runtime_unavailable() -> Value {
    json!({"error": {"code": "runtime_unavailable", "message": "Configuration runtime is not ready", "path": [], "retryable": true}})
}

fn write_error(error: ConfigWriteError) -> Value {
    let (code, message) = match error {
        ConfigWriteError::Conflict { expected, actual } => {
            return json!({"error": {
                "code": "revision_conflict", "message": "Configuration revision is stale",
                "path": ["expected_revision"], "retryable": true,
                "expected_revision": expected, "actual_revision": actual,
            }});
        }
        ConfigWriteError::Exhausted => {
            return json!({"error": {
                "code": "revision_exhausted", "message": "Configuration revision cannot be advanced",
                "path": ["expected_revision"], "retryable": false,
            }});
        }
        ConfigWriteError::Invalid { message, key } => {
            return invalid_value_body(&BTreeMap::new(), &message, key.as_deref());
        }
        ConfigWriteError::Blocked(_) => (
            "config_write_blocked",
            "Configuration is held by a managed operation",
        ),
        ConfigWriteError::Ambiguous { .. }
        | ConfigWriteError::Internal(_)
        | ConfigWriteError::Secret(_)
        | ConfigWriteError::Database(_) => (
            "persistence_indeterminate",
            "Configuration persistence outcome is indeterminate",
        ),
    };
    json!({"error": {"code": code, "message": message, "path": [], "retryable": false}})
}

#[cfg(test)]
mod tests {
    use super::{ConfigWriteError, write_error};
    use serde_json::json;

    #[test]
    fn vocabulary_write_error_preserves_validation_detail() {
        let body = write_error(ConfigWriteError::Invalid {
            message: "m".into(),
            key: Some("voice.whisper_vocabulary".into()),
        });

        assert_eq!(
            body,
            json!({"error": {
                "code": "validation_error",
                "message": "m",
                "path": ["values", "voice", "whisper_vocabulary"],
                "retryable": false,
            }}),
        );
    }

    #[test]
    fn vocabulary_write_error_preserves_keyless_validation_detail() {
        let body = write_error(ConfigWriteError::Invalid {
            message: "m".into(),
            key: None,
        });

        assert_eq!(
            body,
            json!({"error": {
                "code": "validation_error",
                "message": "m",
                "path": ["values"],
                "retryable": false,
            }}),
        );
    }

    #[test]
    fn vocabulary_write_error_redacts_reference_diagnostic() {
        let diagnostic = "FAKE-not-a-secret";
        let body = write_error(ConfigWriteError::Invalid {
            message: diagnostic.into(),
            key: Some("databases.falkordb.password".into()),
        });

        // Match the mask in src/gobby/config/values.py:453.
        assert_eq!(
            body,
            json!({"error": {
                "code": "validation_error",
                "message": "Secret configuration value is invalid",
                "path": ["values", "databases", "falkordb", "password"],
                "retryable": false,
            }}),
        );
        assert!(!body.to_string().contains(diagnostic));
    }
}
