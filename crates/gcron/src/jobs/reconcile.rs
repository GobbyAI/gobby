//! Reconcile daemon-managed job definitions under the scheduler write fence.

use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use serde_json::{Map, Value, json};

use crate::model::{ActionType, CronJob};
use crate::schedule::compute_next_run;
use crate::write::write;

use super::{
    Jobs, NewJob, changes, insert_job, job_from_input, missing, require_future_if_enabled,
    require_system, save, storage_error, validate_definition, validated_next, validation,
};

/// Fields kept from the existing row when a daemon handler is reconciled.
#[derive(Clone, Copy)]
pub enum HandlerSchedule {
    PreserveEnabledAndTimezone,
    FollowConfiguration,
}

impl Jobs {
    pub async fn reconcile_system_definition(
        db: &Pool,
        input: NewJob,
        now: DateTime<Utc>,
    ) -> Result<CronJob, DomainError> {
        Self::reconcile_definition(db, input, now, None).await
    }

    /// Reconcile a named daemon handler during scheduler recovery.
    pub async fn reconcile_daemon_handler(
        db: &Pool,
        input: NewJob,
        now: DateTime<Utc>,
        schedule: HandlerSchedule,
    ) -> Result<CronJob, DomainError> {
        if !input.name.starts_with("gobby:") || input.action_type != ActionType::Handler {
            return Err(validation("A system handler requires a reserved job name"));
        }
        Self::reconcile_definition(db, input, now, Some(schedule)).await
    }

    async fn reconcile_definition(
        db: &Pool,
        input: NewJob,
        now: DateTime<Utc>,
        handler_schedule: Option<HandlerSchedule>,
    ) -> Result<CronJob, DomainError> {
        crate::write::capture(db)?
            .scope(async {
                let mut desired = job_from_input(input, now, true).await;
                validate_definition(&desired)?;
                desired.next_run_at = compute_next_run(&desired.schedule(), now);
                write(db, async |tx| {
                    if let Some(inserted) = insert_job(tx, &desired, true).await? {
                        require_future_if_enabled(&inserted, inserted.next_run_at)?;
                        return Ok(inserted);
                    }
                    let row = tx
                        .query_opt(
                            "SELECT * FROM cron_jobs WHERE name = $1 FOR UPDATE",
                            &[&desired.name],
                        )
                        .await
                        .map_err(storage_error)?
                        .ok_or_else(|| missing("Cron job"))?;
                    let mut existing = CronJob::from_row(&row)?;
                    let id = row.try_get("id").map_err(storage_error)?;
                    if handler_schedule.is_some() && !existing.is_system {
                        tx.execute(
                            "UPDATE cron_jobs SET is_system = TRUE WHERE id = $1",
                            &[&id],
                        )
                        .await
                        .map_err(storage_error)?;
                        existing.is_system = true;
                    }
                    require_system(&existing)?;
                    if matches!(
                        handler_schedule,
                        Some(HandlerSchedule::PreserveEnabledAndTimezone)
                    ) {
                        desired.timezone.clone_from(&existing.timezone);
                    }
                    let mut fields = definition_changes(&existing, &desired, now);
                    if matches!(handler_schedule, Some(HandlerSchedule::FollowConfiguration))
                        && existing.enabled != desired.enabled
                    {
                        fields.insert("enabled".to_owned(), json!(desired.enabled));
                        fields.insert("next_run_at".to_owned(), json!(desired.next_run_at));
                        require_future_if_enabled(&desired, desired.next_run_at)?;
                    }
                    if fields.is_empty() {
                        return Ok(existing);
                    }
                    save(tx, id, fields, now).await
                })
                .await
            })
            .await
    }

    /// Install or repair a daemon-owned handler by its reserved name.
    /// An enabled definition preserves an existing row's disabled or parked state.
    pub async fn reconcile_system_handler(
        db: &Pool,
        input: NewJob,
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        if !input.name.starts_with("gobby:") || input.action_type != ActionType::Handler {
            return Err(validation("A system handler requires a reserved job name"));
        }
        let mut desired = job_from_input(input, now, true).await;
        if desired.enabled {
            desired.next_run_at = validated_next(&desired, now)?;
        }
        write(db, async |tx| {
            if desired.enabled && insert_job(tx, &desired, true).await?.is_some() {
                return Ok(());
            }
            let Some(row) = tx
                .query_opt(
                    "SELECT * FROM cron_jobs WHERE name = $1 FOR UPDATE",
                    &[&desired.name],
                )
                .await
                .map_err(storage_error)?
            else {
                return Ok(());
            };
            let existing = CronJob::from_row(&row)?;
            let id = row.try_get("id").map_err(storage_error)?;
            if !desired.enabled {
                if existing.enabled {
                    let fields = changes([("enabled", json!(false)), ("next_run_at", Value::Null)]);
                    save(tx, id, fields, now).await?;
                }
                return Ok(());
            }
            if !existing.is_system {
                tx.execute(
                    "UPDATE cron_jobs SET is_system = TRUE WHERE id = $1",
                    &[&id],
                )
                .await
                .map_err(storage_error)?;
            }
            let fields = definition_changes(&existing, &desired, now);
            if !fields.is_empty() {
                save(tx, id, fields, now).await?;
            }
            Ok(())
        })
        .await
    }
}

fn definition_changes(
    existing: &CronJob,
    desired: &CronJob,
    now: DateTime<Utc>,
) -> Map<String, Value> {
    let mut fields = [
        (
            "description",
            json!(existing.description),
            json!(desired.description),
        ),
        (
            "schedule_type",
            json!(existing.schedule_type),
            json!(desired.schedule_type),
        ),
        (
            "cron_expr",
            json!(existing.cron_expr),
            json!(desired.cron_expr),
        ),
        (
            "interval_seconds",
            json!(existing.interval_seconds),
            json!(desired.interval_seconds),
        ),
        ("run_at", json!(existing.run_at), json!(desired.run_at)),
        (
            "timezone",
            json!(existing.timezone),
            json!(desired.timezone),
        ),
        (
            "action_type",
            json!(existing.action_type),
            json!(desired.action_type),
        ),
        (
            "action_config",
            json!(existing.action_config),
            json!(desired.action_config),
        ),
    ]
    .into_iter()
    .filter(|(_, before, after)| before != after)
    .map(|(key, _, value)| (key.to_owned(), value))
    .collect::<Map<_, _>>();
    if !fields.is_empty() {
        let next = if existing.enabled && existing.next_run_at.is_some() {
            let mut schedule = desired.schedule();
            schedule.enabled = true;
            compute_next_run(&schedule, now)
        } else {
            None
        };
        fields.insert("next_run_at".to_owned(), json!(next));
    }
    fields
}
