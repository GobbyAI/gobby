//! Dormant native report owner. The communications switch binds these tools.

mod collect;
mod publication;
mod render;
mod repository;
mod snapshot;
mod store;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Timelike, Utc};
use chrono_tz::Tz;
use gobby_comms::attachment_send::operator::{
    DAEMON_RUN_REFUSED, OperatorDirectory, daemon_messaging_project, operator_channel,
    operator_conversation,
};
use gobby_comms::attachment_send::tools::{
    OperatorReportDelivery, SendOperatorAttachmentArgs, send_answer,
};
use gobby_comms::attachment_send::{
    ATTACHMENT_UNAVAILABLE, AttachmentOutcome, AttachmentSend, AttachmentSendRequest,
    OUTCOME_UNKNOWN, SendError, guess_content_type, outbound_session,
};
use gobby_comms::mcp::{CommsTools, SERVER_DESCRIPTION};
use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_core::route_family::BoxFut;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use self::publication::Publication;
use self::snapshot::ReportData;
use self::store::{ReportStore, destination_key, digest};

const REPORT_SCOPE_UNAVAILABLE: &str = "Report workspace is unavailable";
const REPORT_NOT_ADMITTED: &str = "Report artifact is unavailable or outside the report scope";
const ACKNOWLEDGEMENT_FAILED: &str = "Report sent but delivery acknowledgement failed";
const REPORT_SEND_FAILED: &str = "Attachment send failed";
const COMPOSITION_FAILED: &str = "Status report composition failed";

#[derive(Deserialize, JsonSchema)]
struct ComposeArgs {
    channel: String,
    integration_branch: String,
    operator_timezone: String,
    #[serde(default = "default_window")]
    window_seconds: u64,
    #[serde(default = "default_threshold")]
    load_threshold: f64,
}

fn default_window() -> u64 {
    1800
}
fn default_threshold() -> f64 {
    60.0
}

/// The report owner uses the same directory and sender as the ordinary attachment tools.
#[derive(Clone)]
pub struct OperatorReports {
    pool: Arc<Pool>,
    directory: Arc<dyn OperatorDirectory>,
    sender: Arc<dyn AttachmentSend>,
    machine: Uuid,
}

#[derive(PartialEq, Eq)]
struct ReportScope {
    project: Uuid,
    checkout: PathBuf,
    channel_id: Uuid,
    operator_id: Uuid,
    destination: String,
}

impl OperatorReports {
    pub fn new(
        pool: Arc<Pool>,
        directory: Arc<dyn OperatorDirectory>,
        sender: Arc<dyn AttachmentSend>,
        machine: Uuid,
    ) -> Self {
        Self {
            pool,
            directory,
            sender,
            machine,
        }
    }

    async fn admit(&self, context: &ToolContext, channel: &str) -> Result<ReportScope, String> {
        let project = daemon_messaging_project(&self.pool, context).await?;
        self.resolve_scope(project, channel).await
    }

    async fn resolve_scope(&self, project: Uuid, channel: &str) -> Result<ReportScope, String> {
        let configured =
            operator_channel(self.directory.as_ref(), &project.to_string(), channel).await?;
        let conversation = operator_conversation(self.directory.as_ref(), channel).await?;
        if conversation.channel.id != configured.id
            || conversation.channel.config_json != configured.config_json
        {
            return Err(REPORT_SCOPE_UNAVAILABLE.to_owned());
        }
        let checkout = self
            .checkout(project)
            .await
            .map_err(|_| REPORT_SCOPE_UNAVAILABLE.to_owned())?;
        Ok(ReportScope {
            project,
            checkout,
            channel_id: conversation.channel.id,
            operator_id: conversation.identity_id,
            destination: conversation.chat_id,
        })
    }

    async fn checkout(&self, project: Uuid) -> anyhow::Result<PathBuf> {
        let row = self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT root_path FROM project_checkouts WHERE machine_id = $1 AND project_id = $2",
                &[&self.machine, &project],
            )
            .await?;
        let path = PathBuf::from(row.try_get::<_, String>(0)?);
        anyhow::ensure!(path.is_absolute(), "report checkout must be absolute");
        Ok(path)
    }

    fn store(&self, scope: &ReportScope, channel: &str) -> ReportStore {
        ReportStore {
            pool: self.pool.clone(),
            project: scope.project,
            machine: self.machine,
            destination: destination_key(channel, &scope.destination),
        }
    }

    async fn compose(&self, context: &ToolContext, args: ComposeArgs) -> Value {
        if !matches!(context.caller, Some(ToolCaller::DaemonOwned { .. })) {
            return json!({
                "success": false, "code": "forbidden",
                "error": "Status reports are composed by daemon-run steps only",
            });
        }
        let lease =
            FenceCapture::current_for(&self.pool).unwrap_or_else(|| self.pool.capture_fence());
        let scope = match self.admit(context, &args.channel).await {
            Ok(scope) => scope,
            Err(error) => return refusal(&error),
        };
        lease
            .scope(self.compose_report(scope, args))
            .await
            .unwrap_or_else(refusal)
    }

    async fn compose_report(
        &self,
        scope: ReportScope,
        args: ComposeArgs,
    ) -> Result<Value, &'static str> {
        let zone: Tz = args
            .operator_timezone
            .parse()
            .map_err(|_| "Invalid operator timezone")?;
        let policy = self
            .policy(scope.project)
            .await
            .map_err(|_| "Installed project policy is ambiguous or invalid")?;
        let idle_age = policy
            .get("idle_holder_age_seconds")
            .or_else(|| policy.get("report_cadence_seconds"))
            .map_or(Some(args.window_seconds as f64), Value::as_f64)
            .filter(|age| age.is_finite() && *age > 0.0)
            .ok_or("Idle-holder age must be a positive number of seconds")?;
        let roles = excluded_worktree_roles(&policy)?;
        let now = SystemTime::now();
        let since = now
            .checked_sub(Duration::from_secs(args.window_seconds))
            .ok_or("Invalid report window")?;
        let store = self.store(&scope, &args.channel);
        let baseline = store
            .baseline()
            .await
            .map_err(|_| "Delivered report baseline is unavailable or malformed")?;
        let requested = scheduled_mode(&policy, now)?;
        let delta_baseline = baseline.filter(|_| requested == "delta");
        let mode = if delta_baseline.is_some() {
            "delta"
        } else {
            "full"
        };
        let id = store
            .reserve(mode, now)
            .await
            .map_err(|_| COMPOSITION_FAILED)?;

        let mut data = ReportData::with_load(collect::load_average(), args.load_threshold);
        if data.load.is_none() {
            data.gaps.push("load - sample unavailable".to_owned());
        }
        collect::collect_tasks(&self.pool, scope.project, now, since, idle_age, &mut data)
            .await
            .map_err(|_| COMPOSITION_FAILED)?;
        collect::collect_landings(
            &self.pool,
            scope.project,
            &scope.checkout,
            &args.integration_branch,
            since,
            &mut data,
        )
        .await
        .map_err(|_| COMPOSITION_FAILED)?;
        collect::collect_seats_and_worktrees(
            &self.pool,
            scope.project,
            self.machine,
            &args.integration_branch,
            &roles,
            now,
            &mut data,
        )
        .await
        .map_err(|_| COMPOSITION_FAILED)?;
        let mut snapshot = data.snapshot().map_err(|_| COMPOSITION_FAILED)?;
        // An empty section is compatible with Python's snapshot reader and delta iteration.
        snapshot[ReportData::STALLED_SCOPE] = json!({});
        let nominal = render::nominal(&data);
        if let Some(baseline) = &delta_baseline {
            data.delta(&snapshot, &baseline.snapshot)
                .map_err(|_| COMPOSITION_FAILED)?;
        }
        let text = render::markdown(
            &data,
            now,
            since,
            zone,
            delta_baseline.map(|baseline| baseline.created_at),
        );
        let lease =
            FenceCapture::current_for(&self.pool).unwrap_or_else(|| self.pool.capture_fence());
        let publication_lease = lease.clone();
        tokio::spawn(lease.scope(async move {
            let hash = digest(text.as_bytes());
            let publication = tokio::task::spawn_blocking(move || {
                anyhow::ensure!(publication_lease.is_current(), "report publication lease was revoked");
                Publication::write(&scope.checkout, id, text.as_bytes())
            })
                .await.map_err(|_| COMPOSITION_FAILED)?.map_err(|_| COMPOSITION_FAILED)?;
            store.publish(id, publication.path(), &hash, &snapshot).await.map_err(|_| COMPOSITION_FAILED)?;
            Ok(json!({"file_path": publication.retain(), "nominal": nominal, "mode": mode, "run_id": id}))
        })).await.map_err(|_| COMPOSITION_FAILED)?
    }

    async fn policy(&self, project: Uuid) -> anyhow::Result<Map<String, Value>> {
        self.pool
            .read_snapshot(async |tx| {
                gobby_tasks::close::read_installed_project_policy(tx, project)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("ambiguous installed report policy"))
            })
            .await
    }

    async fn send_report(&self, context: &ToolContext, args: SendOperatorAttachmentArgs) -> Value {
        if !matches!(&context.caller, Some(ToolCaller::DaemonOwned { launcher }) if launcher.run_fact().is_some())
        {
            return refusal(DAEMON_RUN_REFUSED);
        }
        let lease =
            FenceCapture::current_for(&self.pool).unwrap_or_else(|| self.pool.capture_fence());
        let scope = match self.admit(context, &args.channel).await {
            Ok(scope) => scope,
            Err(error) => return refusal(&error),
        };
        let Some(cap) = self.sender.max_bytes() else {
            return refusal(ATTACHMENT_UNAVAILABLE);
        };
        let session_id = match outbound_session(&self.pool, context, None).await {
            Ok(session_id) => session_id,
            Err(error) => return error,
        };
        let store = self.store(&scope, &args.channel);
        let path = Path::new(&args.file_path);
        let captured = match store
            .capture(&scope.checkout.join(".gobby/reports"), path, cap)
            .await
        {
            Ok(captured) => captured,
            Err(_) => return refusal(REPORT_NOT_ADMITTED),
        };
        let source_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned();
        let content_type = args
            .content_type
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| {
                let name = args
                    .filename
                    .as_deref()
                    .filter(|name| !name.is_empty())
                    .unwrap_or(&source_name);
                guess_content_type(name).to_owned()
            });
        let metadata = serde_json::Map::from_iter([
            (
                "platform_destination".to_owned(),
                Value::String(scope.destination.clone()),
            ),
            ("thread_id".to_owned(), Value::Null),
        ]);
        let request = AttachmentSendRequest {
            channel_name: args.channel,
            bytes: captured.bytes,
            source_name,
            filename: args.filename,
            content_type,
            caption: args.caption,
            session_id,
            metadata: Some(metadata),
        };
        let sender = self.sender.clone();
        match self
            .resolve_scope(scope.project, &request.channel_name)
            .await
        {
            Ok(current) if current == scope => {}
            Ok(_) => return refusal(REPORT_SCOPE_UNAVAILABLE),
            Err(error) => return refusal(&error),
        }
        if let Err(error) = daemon_messaging_project(&self.pool, context).await {
            return refusal(error);
        }
        if !lease.is_current() {
            return refusal(REPORT_SCOPE_UNAVAILABLE);
        }
        // Once started, this task owns both delivery and its acknowledgement.
        // Dropping the caller's future only discards the response.
        tokio::spawn(lease.scope(async move {
            let outcome = sender.send_attachment(&request).await;
            match outcome {
                Ok(AttachmentOutcome::Sent { ref message, .. }) => {
                    if let Some(record) = captured.record {
                        let id = message
                            .get("id")
                            .and_then(Value::as_str)
                            .and_then(|id| Uuid::parse_str(id).ok())
                            .filter(|id| !id.is_nil());
                        let Some(id) = id else {
                            return refusal(ACKNOWLEDGEMENT_FAILED);
                        };
                        if store.acknowledge(&record, id).await.is_err() {
                            return refusal(ACKNOWLEDGEMENT_FAILED);
                        }
                    }
                    send_answer(outcome)
                }
                Ok(AttachmentOutcome::Failed {
                    mut message,
                    attachment,
                    ..
                }) => {
                    message.insert("error".into(), Value::String(REPORT_SEND_FAILED.into()));
                    send_answer(Ok(AttachmentOutcome::Failed {
                        message,
                        attachment,
                        error: Some(REPORT_SEND_FAILED.into()),
                    }))
                }
                Err(SendError::Unknown) => refusal(OUTCOME_UNKNOWN),
                _ => refusal(REPORT_SEND_FAILED),
            }
        }))
        .await
        .unwrap_or_else(|_| refusal(OUTCOME_UNKNOWN))
    }
}

impl ToolFamily for OperatorReports {
    fn server(&self) -> ToolServer {
        let reports = self.clone();
        let compose = ToolDefinition::new(
            "compose_status_report",
            "Compose the project's operator status report from hub evidence, git and live agent runs, and write it under the project's reports directory. Daemon-run steps only; deliver the returned file_path with send_operator_attachment.",
            move |context: ToolContext, args: ComposeArgs| {
                let reports = reports.clone();
                async move { Ok::<Value, ToolError>(reports.compose(&context, args).await) }
            },
        );
        ToolServer::new(CommsTools::SERVER, SERVER_DESCRIPTION, vec![compose])
    }
}

impl OperatorReportDelivery for OperatorReports {
    fn deliver<'a>(
        &'a self,
        context: &'a ToolContext,
        args: SendOperatorAttachmentArgs,
    ) -> BoxFut<'a, Value> {
        Box::pin(self.send_report(context, args))
    }
}

fn refusal(error: &str) -> Value {
    json!({"success": false, "error": error})
}

fn excluded_worktree_roles(policy: &Map<String, Value>) -> Result<Vec<String>, &'static str> {
    let invalid = "Report worktree role exclusions must be a list of strings";
    let Some(roles) = policy.get("status_report_excluded_worktree_roles") else {
        return Ok(vec!["main".to_owned(), "wiki".to_owned()]);
    };
    roles
        .as_array()
        .ok_or(invalid)?
        .iter()
        .map(|role| role.as_str().map(str::to_owned).ok_or(invalid))
        .collect()
}

fn scheduled_mode(
    policy: &Map<String, Value>,
    now: SystemTime,
) -> Result<&'static str, &'static str> {
    let mut selected = None;
    for (mode, key, default) in [
        ("full", "full_report_minutes", "00-29 UTC"),
        ("delta", "delta_report_minutes", "30-59 UTC"),
    ] {
        let invalid = "Invalid report minute range";
        let raw = policy
            .get(key)
            .map_or(Some(default), Value::as_str)
            .ok_or(invalid)?;
        let (span, time_zone) = raw.split_once(char::is_whitespace).ok_or(invalid)?;
        let (start, end) = span.split_once('-').ok_or(invalid)?;
        let minute = |text: &str| {
            (text.len() <= 2 && text.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| text.parse::<u32>().ok())
                .flatten()
                .filter(|value| *value <= 59)
                .ok_or(invalid)
        };
        let (start, end) = (minute(start)?, minute(end)?);
        if start > end {
            return Err(invalid);
        }
        let zone: Tz = time_zone.trim_start().parse().map_err(|_| invalid)?;
        let local = DateTime::<Utc>::from(now).with_timezone(&zone).minute();
        if (start..=end).contains(&local) && selected.replace(mode).is_some() {
            return Err("Report schedule must select exactly one mode");
        }
    }
    selected.ok_or("Report schedule must select exactly one mode")
}
