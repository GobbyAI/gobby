use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::family::FamilyContext;
use gobby_core::postgres_pool::Pool;
use gobby_core::project::PERSONAL_PROJECT_ID;
use gobby_cron::jobs::{HandlerSchedule, Jobs, NewJob};
use gobby_cron::model::ActionType;
use gobby_cron::schedule::ScheduleType;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::NativeCronHandlers;

pub(crate) const WORKSPACE_HANDLER: &str = "agent.workspaces";
pub(crate) use gobby_codeindex::jobs::nightly::production::HANDLER as NIGHTLY_HANDLER;

pub(crate) fn nightly_cut(ctx: &FamilyContext) -> bool {
    super::scheduler_cut(ctx)
        && ctx
            .extension::<NativeCronHandlers>()
            .is_some_and(|handlers| handlers.get(NIGHTLY_HANDLER).is_some())
}

pub(super) async fn reconcile(
    ctx: &FamilyContext,
    pool: &Pool,
    native_names: &[&str],
    now: DateTime<Utc>,
) -> Result<(), DomainError> {
    if native_names.contains(&WORKSPACE_HANDLER) {
        let job = definition(
            "gobby:agent-workspaces",
            "Commit agent workspace changes to the daemon-owned repository",
            "30 3 * * *",
            "",
            true,
            Map::from_iter([("handler".to_owned(), json!(WORKSPACE_HANDLER))]),
        );
        Jobs::reconcile_daemon_handler(pool, job, now, HandlerSchedule::PreserveEnabledAndTimezone)
            .await?;
    }
    if native_names.contains(&NIGHTLY_HANDLER) {
        let epoch = ctx.config_epoch();
        Jobs::reconcile_daemon_handler(
            pool,
            nightly_job(&epoch.active_values),
            now,
            HandlerSchedule::FollowConfiguration,
        )
        .await?;
    }
    Ok(())
}

fn nightly_job(values: &Map<String, Value>) -> NewJob {
    const DESCRIPTION: &str = "Nightly code-index repair and graph reconciliation";
    let text = |key, fallback| values.get(key).and_then(Value::as_str).unwrap_or(fallback);
    let number = |key, fallback| values.get(key).and_then(Value::as_u64).unwrap_or(fallback);
    let config = Map::from_iter([
        ("handler".to_owned(), json!(NIGHTLY_HANDLER)),
        ("purpose".to_owned(), json!(DESCRIPTION)),
        (
            "timeout_seconds".to_owned(),
            json!(number("code_index.nightly_repair_timeout_seconds", 28_800)),
        ),
        (
            "concurrency".to_owned(),
            json!(number("code_index.nightly_repair_concurrency", 1)),
        ),
        (
            "log_file".to_owned(),
            json!(text(
                "code_index.maintenance_log_file",
                "~/.gobby/logs/code-index-maintenance.log"
            )),
        ),
    ]);
    definition(
        "gobby:code-index-nightly-repair",
        DESCRIPTION,
        text("code_index.nightly_repair_cron", "0 2 * * *"),
        text("code_index.nightly_repair_timezone", ""),
        values
            .get("code_index.nightly_repair_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        config,
    )
}

fn definition(
    name: &str,
    description: &str,
    cron_expr: &str,
    timezone: &str,
    enabled: bool,
    action_config: Map<String, Value>,
) -> NewJob {
    NewJob {
        project_id: Uuid::parse_str(PERSONAL_PROJECT_ID).expect("Personal has a fixed UUID"),
        name: name.to_owned(),
        display_name: None,
        description: Some(description.to_owned()),
        schedule_type: ScheduleType::Cron,
        cron_expr: Some(cron_expr.to_owned()),
        interval_seconds: None,
        run_at: None,
        timezone: timezone.to_owned(),
        action_type: ActionType::Handler,
        action_config,
        enabled,
    }
}
