use gobby_core::domain_error::DomainError;
use gobby_core::mcp::LauncherScope;
use gobby_core::postgres_pool::Transaction;
use serde_json::{Map, Value};
use tokio::sync::oneshot;
use uuid::Uuid;

use super::{RunControl, RunRequest, RunResult, RunStartError, fail_unfinished};
use crate::executions::CreateExecution;
use crate::executor::{BoxFuture, ExecuteRequest, RegisterSession, python_json};
use crate::render::input_refusal;

/// A caller's durable link to the execution, written in the execution insert transaction.
pub type LaunchLink = Box<
    dyn for<'a, 'db> FnOnce(&'a Transaction<'db>, Uuid) -> BoxFuture<'a, Result<(), DomainError>>
        + Send,
>;

pub struct ScheduledPipeline {
    execution_id: Uuid,
    finished: oneshot::Receiver<RunResult>,
}

impl ScheduledPipeline {
    pub fn execution_id(&self) -> Uuid {
        self.execution_id
    }
}

pub(super) struct PreparedLaunch {
    input: CreateExecution,
    request: ExecuteRequest,
}

impl RunControl {
    /// Starts a cron pipeline only after the caller has durably linked its occurrence.
    pub async fn launch_scheduled(
        &self,
        name: String,
        inputs: Map<String, Value>,
        project_id: Uuid,
        external_id: String,
        link: LaunchLink,
    ) -> Result<ScheduledPipeline, RunStartError> {
        self.run_lease()
            .map_err(RunStartError::Storage)?
            .scope(async move {
                let mut prepared = self
                    .prepare_launch(RunRequest {
                        name,
                        inputs,
                        project_id,
                        session_id: None,
                        continuation_prompt: None,
                        launcher: LauncherScope::unbound(),
                    })
                    .await?;
                self.store
                    .check_run_lease()
                    .map_err(RunStartError::Storage)?;
                let session = self
                    .sessions
                    .register_cron(RegisterSession {
                        external_id,
                        source: "cron".to_owned(),
                        project_id,
                        parent_session_id: self.executor.system_session_id(),
                        agent_depth: 0,
                    })
                    .await
                    .map_err(|_| {
                        RunStartError::Storage(DomainError::internal(std::io::Error::other(
                            format!(
                                "pipeline '{}' could not create its cron session",
                                prepared.input.pipeline_name
                            ),
                        )))
                    })?;
                prepared.input.session_id = Some(session.id);
                prepared.request.session_id = Some(session.id);
                let (reply, finished) = oneshot::channel();
                let execution_id = self.admit_launch(prepared, Some(reply), Some(link)).await?;
                Ok(ScheduledPipeline {
                    execution_id,
                    finished,
                })
            })
            .await
    }

    pub async fn wait_scheduled(&self, run: &mut ScheduledPipeline) -> RunResult {
        self.wait_for_run(run.execution_id, &mut run.finished).await
    }

    /// Stops this process's work on the execution without changing its durable rows.
    pub async fn stop_scheduled(&self, run: &ScheduledPipeline) {
        self.drop_run(run.execution_id).await;
    }

    pub async fn timeout_scheduled(
        &self,
        run: &ScheduledPipeline,
        error: &str,
    ) -> Result<(), DomainError> {
        let execution_id = run.execution_id;
        self.run_lease()?
            .scope(async {
                let _turn = self.turn(execution_id).await;
                self.store.check_run_lease()?;
                self.drop_run(execution_id).await;
                self.store.check_run_lease()?;
                fail_unfinished(&self.store, execution_id, error).await?;
                self.store.check_run_lease()?;
                let row = self.store.get_execution(execution_id).await?;
                let child = self
                    .child_session(execution_id)
                    .await
                    .map_err(|error| DomainError::internal(std::io::Error::other(error)))?;
                self.executor
                    .close_pipeline_session(child, row.and_then(|row| row.session_id))
                    .await;
                Ok(())
            })
            .await
    }

    pub(super) async fn prepare_launch(
        &self,
        request: RunRequest,
    ) -> Result<PreparedLaunch, RunStartError> {
        let RunRequest {
            name,
            inputs,
            project_id,
            session_id,
            continuation_prompt,
            launcher,
        } = request;
        let pipeline = self.enabled(&name, project_id).await?;
        if let Some(refusal) = input_refusal(&pipeline, &inputs) {
            return Err(RunStartError::Inputs(refusal));
        }
        let input = CreateExecution {
            pipeline_name: name,
            inputs_json: Some(python_json(&Value::Object(inputs.clone()))),
            session_id,
            continuation_prompt,
            definition_json: Some(python_json(&pipeline)),
            project_id: Some(project_id),
            ..CreateExecution::default()
        };
        let mut request = ExecuteRequest::new(pipeline, inputs, project_id, launcher);
        request.session_id = session_id;
        Ok(PreparedLaunch { input, request })
    }

    pub(super) async fn admit_launch(
        &self,
        prepared: PreparedLaunch,
        reply: Option<oneshot::Sender<RunResult>>,
        link: Option<LaunchLink>,
    ) -> Result<Uuid, RunStartError> {
        let PreparedLaunch { input, request } = prepared;
        let scheduled = link.is_some();
        let execution = self
            .store
            .launch_execution(input, &request.launcher, link)
            .await
            .map_err(RunStartError::Storage)?;
        // A cancel that came before this turn has settled the row, and the run then claims nothing.
        let _turn = self.turn(execution.id).await;
        self.store
            .check_run_lease()
            .map_err(RunStartError::Storage)?;
        if !scheduled {
            self.store_subscription(execution.id, request.session_id)
                .await;
        }
        self.store
            .check_run_lease()
            .map_err(RunStartError::Storage)?;
        self.execute(execution.id, request, reply);
        Ok(execution.id)
    }
}
