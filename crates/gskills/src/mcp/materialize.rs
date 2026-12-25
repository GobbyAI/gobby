//! Dormant `materialize_skill_scripts`, composed only when the host binds a home root and
//! the shared child owner. Python: `mcp_proxy/tools/skills/materialize_skill_scripts.py`
//! over `skills/materialization.py`.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};

use gobby_core::domain_error::DomainError;
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use uuid::Uuid;

use super::install::caller_project;
use super::require_caller;
use crate::delivery::is_external_source;
use crate::files::sha256_hex;
#[cfg(windows)]
use crate::materialize::publish_pinned;
#[cfg(not(windows))]
use crate::materialize::publish_scripts;
use crate::materialize::{MaterializeError, ScriptSnapshot};
use crate::registry::{Failure, Registry};
use crate::repo;
use crate::runtime::{self, ChildRunner};
use crate::scanner::ScanFile;
use crate::script_cache::blocking;

const TOOL: &str = "materialize_skill_scripts";

#[cfg(all(test, windows))]
mod windows_tests;

/// A shared run's answer: the tool reply, or a database failure's code and message.
type Outcome = Result<Value, (String, String)>;
type Reply = Pin<Box<dyn Future<Output = Result<Value, ToolError>> + Send>>;
type Key = (Option<Uuid>, String);

/// What the gateway's tool family holds: one materializer, whatever runner it was built with.
pub trait ScriptMaterialization: Send + Sync {
    /// Materialize the scripts of the skill `name` resolves to for `project`. Concurrent
    /// calls for the same project and name share one run, which a cancelled caller does not
    /// stop.
    fn materialize(&self, project: Option<Uuid>, name: String) -> Reply;
}

/// Publishes a skill's scripts under `home` and prepares their runtime through `runner`.
pub struct ScriptMaterializer<R> {
    inner: Arc<Inner<R>>,
}

struct Inner<R> {
    registry: Arc<Registry>,
    home: PathBuf,
    runner: R,
    inflight: Mutex<HashMap<Key, watch::Receiver<Option<Outcome>>>>,
}

impl<R: ChildRunner + Send + Sync + 'static> ScriptMaterializer<R> {
    /// `home` is the host's Gobby home; generations go under its `cache/skill-scripts`.
    pub fn new(registry: Arc<Registry>, home: PathBuf, runner: R) -> Self {
        Self {
            inner: Arc::new(Inner {
                registry,
                home,
                runner,
                inflight: Mutex::new(HashMap::new()),
            }),
        }
    }
}

impl<R: ChildRunner + Send + Sync + 'static> ScriptMaterialization for ScriptMaterializer<R> {
    fn materialize(&self, project: Option<Uuid>, name: String) -> Reply {
        let key = (project, name);
        let mut receiver = {
            let mut inflight = self
                .inner
                .inflight
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            match inflight.get(&key) {
                Some(receiver) => receiver.clone(),
                None => {
                    let (sender, receiver) = watch::channel(None);
                    inflight.insert(key.clone(), receiver.clone());
                    let clear = Clear {
                        inner: Arc::clone(&self.inner),
                        key,
                        receiver: receiver.clone(),
                    };
                    tokio::spawn(async move {
                        let outcome = clear.inner.run(clear.key.0, &clear.key.1).await;
                        sender.send_replace(Some(outcome));
                        drop(clear);
                    });
                    receiver
                }
            }
        };
        Box::pin(async move {
            let outcome = receiver
                .wait_for(Option::is_some)
                .await
                .ok()
                .and_then(|outcome| outcome.clone());
            match outcome {
                Some(Ok(reply)) => Ok(reply),
                Some(Err((code, message))) => Err(ToolError::Failed { code, message }),
                // The shared run ended without an answer.
                None => Ok(failure(&MaterializeError::Interrupted.to_string())),
            }
        })
    }
}

/// Forgets a finished run, so the next call for its key starts a fresh one.
struct Clear<R> {
    inner: Arc<Inner<R>>,
    key: Key,
    receiver: watch::Receiver<Option<Outcome>>,
}

impl<R> Drop for Clear<R> {
    fn drop(&mut self) {
        let mut inflight = self
            .inner
            .inflight
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if inflight
            .get(&self.key)
            .is_some_and(|receiver| receiver.same_channel(&self.receiver))
        {
            inflight.remove(&self.key);
        }
    }
}

/// One resolved skill revision and its live scripts, read by a single statement.
struct StoredSkill {
    id: String,
    name: String,
    content: String,
    source_type: Option<String>,
    metadata: Option<Map<String, Value>>,
    files: Vec<StoredScript>,
}

#[derive(Deserialize)]
struct StoredScript {
    path: Option<String>,
    content: Option<String>,
    content_hash: Option<String>,
}

impl<R: ChildRunner + Send + Sync + 'static> Inner<R> {
    async fn run(&self, project: Option<Uuid>, name: &str) -> Outcome {
        match self.snapshot(project, name).await {
            Ok(Some(skill)) => Ok(self
                .prepare(skill)
                .await
                .unwrap_or_else(|error| failure(&error))),
            Ok(None) => Ok(failure(&format!("Skill not found: {name}"))),
            Err(error) => Err((
                error.class().as_str().to_ascii_uppercase(),
                error.message().to_owned(),
            )),
        }
    }

    /// Python `get_skill_with_scripts`: the skill `name` resolves to for `project`, with its
    /// live script files.
    async fn snapshot(
        &self,
        project: Option<Uuid>,
        name: &str,
    ) -> Result<Option<StoredSkill>, DomainError> {
        let row = self
            .registry
            .pool()
            // One repeatable-read snapshot, so the row the caller's scope selects is the row
            // whose content and scripts are read.
            .read_snapshot(async |tx| -> Result<_, Failure> {
                let Some(summary) = repo::by_name(tx, project, name).await? else {
                    return Ok(None);
                };
                let row = tx
                    .query_opt(
                        "SELECT s.name, s.content, s.source_type,
                                COALESCE(s.metadata, 'null'::jsonb)::text,
                                COALESCE((
                                    SELECT json_agg(json_build_object(
                                        'path', f.path, 'content', f.content,
                                        'content_hash', f.content_hash) ORDER BY f.path)
                                      FROM skill_files f
                                     WHERE f.skill_id = s.id AND f.deleted_at IS NULL
                                       AND f.file_type = 'script' AND f.path LIKE 'scripts/%'
                                ), '[]'::json)::text
                           FROM skills s WHERE s.id = $1 AND s.deleted_at IS NULL",
                        &[&summary.id],
                    )
                    .await?;
                Ok(row.map(|row| (summary.id, row)))
            })
            .await?;
        let Some((id, row)) = row else {
            return Ok(None);
        };
        let metadata: &str = row.get(3);
        let files: &str = row.get(4);
        let metadata = match serde_json::from_str(metadata).map_err(DomainError::internal)? {
            Value::Object(metadata) => Some(metadata),
            _ => None,
        };
        Ok(Some(StoredSkill {
            id: id.to_string(),
            name: row.get(0),
            content: row.get(1),
            source_type: row.get(2),
            metadata,
            files: serde_json::from_str(files).map_err(DomainError::internal)?,
        }))
    }

    /// Python `_materialize_snapshot`: publish the generation, then prepare its runtime.
    async fn prepare(&self, skill: StoredSkill) -> Result<Value, String> {
        self.prepare_with(
            skill,
            #[cfg(all(test, windows))]
            |_| {},
        )
        .await
    }

    async fn prepare_with(
        &self,
        skill: StoredSkill,
        #[cfg(all(test, windows))] mut before_verify: impl FnMut(
            &mut crate::materialize::PinnedPublishedScripts,
        ) + Send,
    ) -> Result<Value, String> {
        let mut scripts = Vec::with_capacity(skill.files.len());
        for file in &skill.files {
            let (Some(path), Some(content), Some(hash)) =
                (&file.path, &file.content, &file.content_hash)
            else {
                return Err("Skill storage returned an incomplete script record".to_owned());
            };
            if sha256_hex(content) != *hash {
                return Err(format!("Stored content hash mismatch for {path}"));
            }
            scripts.push((path.clone(), content.clone()));
        }
        let external = is_external_source(skill.source_type.as_deref());
        let home = self.home.clone();
        let (home, publication) = blocking(move || -> Result<_, MaterializeError> {
            #[cfg(not(windows))]
            let home = std::fs::canonicalize(&home)?;
            let files: Vec<ScanFile<'_>> = scripts
                .iter()
                .map(|(path, content)| ScanFile { path, content })
                .collect();
            let snapshot = ScriptSnapshot {
                skill_id: &skill.id,
                skill_name: &skill.name,
                source_type: skill.source_type.as_deref(),
                external,
                body: &skill.content,
                files: &files,
                metadata: skill.metadata.as_ref(),
            };
            #[cfg(windows)]
            let published = publish_pinned(&home, &snapshot)?;
            #[cfg(not(windows))]
            let published = publish_scripts(&home, &snapshot)?;
            Ok((home, published))
        })
        .await
        .map_err(|error| MaterializeError::from(error).to_string())?
        .map_err(|error| error.to_string())?;
        #[cfg(all(test, windows))]
        let mut publication = publication;
        #[cfg(all(test, windows))]
        before_verify(&mut publication);
        #[cfg(windows)]
        publication
            .verify_path()
            .map_err(|error| error.to_string())?;
        #[cfg(windows)]
        let published = &publication.published;
        #[cfg(not(windows))]
        let published = &publication;
        let node = runtime::node_state(
            &self.runner,
            published.scripts_dir(),
            published.node_floor.as_deref(),
        )
        .await;
        let browser_cache = home.join("cache").join("puppeteer");
        let dependencies =
            runtime::ensure_dependencies(&self.runner, published, external, &node, &browser_cache)
                .await
                .map_err(|error| error.to_string())?;
        let browser =
            runtime::ensure_browser(&self.runner, &home, published, dependencies.ready, external)
                .await
                .map_err(|error| error.to_string())?;
        let parser_warning = join_warnings(
            published
                .runtime_warning
                .iter()
                .chain(&node.warning)
                .chain(&dependencies.warning)
                .chain(&published.warnings),
        );
        #[cfg(all(test, windows))]
        before_verify(&mut publication);
        #[cfg(windows)]
        publication
            .verify_path()
            .map_err(|error| error.to_string())?;
        #[cfg(windows)]
        let published = &publication.published;
        Ok(json!({
            "scripts_dir": published.scripts_dir().to_string_lossy(),
            "files_written": published.files_written,
            "environment": {"PUPPETEER_CACHE_DIR": browser_cache.to_string_lossy()},
            "parser_deps": {"installed": dependencies.ready, "warning": parser_warning},
            "browser": {"ready": browser.ready, "warning": browser.warning},
            "node": {"version": node.version, "satisfies_floor": node.satisfies_floor},
        }))
    }
}

/// Python `_join_warnings`: each distinct warning once, in order.
fn join_warnings<'a>(warnings: impl Iterator<Item = &'a String>) -> Option<String> {
    let mut distinct: Vec<&str> = Vec::new();
    for warning in warnings.filter(|warning| !warning.is_empty()) {
        if !distinct.contains(&warning.as_str()) {
            distinct.push(warning);
        }
    }
    (!distinct.is_empty()).then(|| distinct.join("; "))
}

pub(super) fn tool(materializer: &Arc<dyn ScriptMaterialization>) -> ToolDefinition {
    let materializer = Arc::clone(materializer);
    ToolDefinition::from_input_schema(
        TOOL,
        "Materialize a skill's scripts into Gobby's content-addressed cache.",
        json!({
            "type": "object",
            "properties": {"name": {"type": "string"}},
            "required": ["name"],
        }),
        move |context, value| {
            let materializer = Arc::clone(&materializer);
            async move { run(materializer.as_ref(), &context, value).await }
        },
    )
    .read_only(false)
}

#[derive(Deserialize)]
struct Args {
    name: String,
}

async fn run(
    materializer: &dyn ScriptMaterialization,
    context: &ToolContext,
    value: Value,
) -> Result<Value, ToolError> {
    require_caller(context)?;
    let args: Args = serde_json::from_value(value).map_err(|_| {
        ToolError::InvalidArguments("Invalid skill materialization arguments".to_owned())
    })?;
    materializer
        .materialize(caller_project(context), args.name)
        .await
}

fn failure(message: &str) -> Value {
    json!({"success": false, "error": message})
}
