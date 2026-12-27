//! Command effects owned by the native hook door.

mod runner;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use gobby_agents::messaging::mailbox::{Mailbox, Message, WakeDispatcher, WakeOutcome};
use gobby_core::child::{CancelSignal, ProviderEnvironment};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{FenceCapture, Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_skills::mcp::{ScriptMaterialization, ScriptMaterializer};
use gobby_skills::registry::Registry;
use gobby_skills::runtime::SharedChildren;
use gobby_workflows::engine::external_commands::{
    CommandRunner, MaterializeFailed, MaterializedScripts, RunCommandAudit, RunCommandHost,
    SpawnRefused, Stream,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) fn command_host(
    pool: Arc<Pool>,
    home: PathBuf,
    mut environment: ProviderEnvironment,
    watchdog: PathBuf,
) -> Arc<dyn RunCommandHost> {
    // The daemon already removes inherited terminal identity and launch credentials.
    // Match the Python runner's additional removal for hook commands.
    environment.remove(OsStr::new("CLAUDECODE"));
    let children = SharedChildren::new(
        watchdog.clone(),
        environment.clone(),
        CancelSignal::new(),
        None,
    );
    let registry = Arc::new(Registry::with_shared_pool(Arc::clone(&pool), |_| {}));
    Arc::new(Host {
        materializer: ScriptMaterializer::new(registry, home, children),
        mailbox: Mailbox::new(Arc::clone(&pool), Arc::new(NoWake)),
        runner: Arc::new(runner::Runner {
            environment,
            watchdog,
            pool: Arc::clone(&pool),
        }),
        pool,
    })
}

struct Host {
    materializer: ScriptMaterializer<SharedChildren>,
    mailbox: Mailbox,
    pool: Arc<Pool>,
    runner: Arc<dyn CommandRunner>,
}

#[derive(Deserialize)]
struct ScriptLocation {
    scripts_dir: PathBuf,
    environment: BTreeMap<String, String>,
}

impl RunCommandHost for Host {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn runner(&self) -> Arc<dyn CommandRunner> {
        Arc::clone(&self.runner)
    }

    fn materialize<'a>(
        &'a self,
        skill: &'a str,
        project: Option<Uuid>,
    ) -> BoxFut<'a, Result<MaterializedScripts, MaterializeFailed>> {
        Box::pin(async move {
            let value = self
                .materializer
                .materialize(project, skill.to_owned())
                .await
                .map_err(|_| MaterializeFailed)?;
            let location: ScriptLocation =
                serde_json::from_value(value).map_err(|_| MaterializeFailed)?;
            Ok(MaterializedScripts {
                scripts_dir: location.scripts_dir,
                environment: location.environment,
            })
        })
    }

    fn audit(&self, record: RunCommandAudit) -> BoxFut<'_, ()> {
        Box::pin(async move {
            let row = json!({
                "phase": record.phase.as_str(),
                "skill": record.skill,
                "script": record.script,
                "duration_ms": record.duration.as_secs_f64() * 1000.0,
                "exit_code": record.exit_code,
                "stdout_bytes": record.stdout_bytes,
                "stderr_bytes": record.stderr_bytes,
                "timeout_seconds": record.timeout.as_secs_f64(),
                "overflow_stream": record.overflow_stream.map(Stream::as_str),
                "background": record.background,
            });
            let written = self
                .pool
                .transaction(None, async |txn| {
                    txn.execute(
                        "INSERT INTO workflow_audit_log (session_id, step, event_type, rule_id, result, context) \
                         VALUES ($1, $2, 'effect', $3, $4, $5)",
                        &[
                            &record.platform_session_id,
                            &record.rule_name,
                            &record.rule_id.to_string(),
                            &record.status.as_str(),
                            &row,
                        ],
                    )
                    .await
                })
                .await;
            match written {
                Ok(_) => (),
                Err(TransactionError::Pool(_)) => {
                    tracing::warn!(target: "gobby.hooks", "could not acquire database for command effect audit");
                }
                Err(_) => {
                    tracing::warn!(target: "gobby.hooks", "command effect audit write failed");
                }
            }
        })
    }

    fn deliver(&self, session: Uuid, context: String) -> BoxFut<'_, ()> {
        Box::pin(async move {
            if self
                .mailbox
                .write_command_result(session, &context, Value::Null)
                .await
                .is_err()
            {
                tracing::warn!(target: "gobby.hooks", session = %session, "command result queue write failed");
            }
        })
    }

    fn spawn(&self, work: BoxFut<'static, ()>) -> Result<(), SpawnRefused> {
        // The runtime owns detached jobs. Shutdown drops their command owners and
        // dedupe claims, and the watchdog stops any remaining owned child group.
        let runtime = tokio::runtime::Handle::try_current().map_err(|_| SpawnRefused)?;
        drop(runtime.spawn(FenceCapture::carry(work)));
        Ok(())
    }
}

struct NoWake;

impl WakeDispatcher for NoWake {
    fn dispatch<'a>(
        &'a self,
        _: &'a [Message],
    ) -> BoxFut<'a, Result<Vec<WakeOutcome>, DomainError>> {
        Box::pin(async {
            Err(DomainError::new(
                DomainErrorClass::Internal,
                "command results use queued delivery",
            ))
        })
    }
}

#[cfg(test)]
mod tests;
