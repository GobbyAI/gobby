mod deletion;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, Utc};
use chrono_tz::Tz;
use gobby_core::domain_error::{DomainError, DomainErrorClass as Class};
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use tokio_postgres::error::SqlState;
use tokio_postgres::{Client, Row};
use uuid::Uuid;

use crate::model::{ActionType, CronJob};
use crate::output_files::OutputFiles;
use crate::schedule::{ScheduleType, compute_next_run, valid_cron_expression};
use crate::write::write;

use self::deletion::{Selection, delete_jobs};

pub(crate) const SYSTEM_JOB_REQUIRED: &str = "This operation requires a system-managed cron job";
const MIN_INTERVAL_SECONDS: i64 = 60;
const DEFAULT_LIMIT: u32 = 50;
const MAX_LIMIT: u32 = 200;
pub(crate) const FUTURE_SCHEDULE_REQUIRED: &str =
    "Enabled cron job requires a valid future schedule";
pub(crate) const REMOVED_NAMES: &[&str] = &[
    "gobby:dispatcher",
    "gobby:pipeline-heartbeat",
    "synthesis-reports",
];
pub(crate) const RETIRED_PREFIX: &str = "gobby:codewiki-nightly:";
const RETIRED_PRUNE_PREFIX: &str = "gobby:retired:code-index-prune:";
const RETIRED_PREFIXES: &[&str] = &[RETIRED_PREFIX, RETIRED_PRUNE_PREFIX];
pub const CODE_INDEX_PRUNE_HANDLER: &str = "code-index:prune";

#[derive(Debug)]
pub struct NewJob {
    pub project_id: Uuid,
    pub name: String,
    pub display_name: Option<String>,
    pub description: Option<String>,
    pub schedule_type: ScheduleType,
    pub cron_expr: Option<String>,
    pub interval_seconds: Option<i32>,
    pub run_at: Option<DateTime<Utc>>,
    pub timezone: String,
    pub action_type: ActionType,
    pub action_config: Map<String, Value>,
    pub enabled: bool,
}

/// Fields kept from the existing row when a daemon handler is reconciled.
#[derive(Clone, Copy)]
pub enum HandlerSchedule {
    PreserveEnabledAndTimezone,
    FollowConfiguration,
}

#[derive(Debug, Deserialize)]
#[serde(transparent)]
pub struct JobPatch(pub Map<String, Value>);

#[derive(Debug, Default)]
pub struct JobQuery<'a> {
    pub project_id: Option<Uuid>,
    pub enabled: Option<bool>,
    pub is_system: Option<bool>,
    pub exclude_retired: bool,
    pub limit: Option<u32>,
    pub cursor: Option<&'a str>,
}

#[derive(Debug)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub next_cursor: Option<String>,
}

/// A missing field keeps the scheduler's stored value.
#[derive(Debug, Default)]
pub struct SystemBookkeeping {
    pub next_run_at: Option<Option<DateTime<Utc>>>,
    pub last_run_at: Option<Option<DateTime<Utc>>>,
    pub last_status: Option<Option<String>>,
    pub consecutive_failures: Option<i32>,
}

pub struct Jobs;

impl Jobs {
    pub(crate) async fn by_id(
        db: &Client,
        project_id: Option<Uuid>,
        id: Uuid,
    ) -> Result<Option<CronJob>, DomainError> {
        db.query_opt(
            "SELECT * FROM cron_jobs WHERE id = $1 AND ($2::uuid IS NULL OR project_id = $2)",
            &[&id, &project_id],
        )
        .await
        .map_err(storage_error)?
        .as_ref()
        .map(CronJob::from_row)
        .transpose()
    }

    pub(crate) async fn by_name(db: &Client, name: &str) -> Result<Option<CronJob>, DomainError> {
        db.query_opt("SELECT * FROM cron_jobs WHERE name = $1", &[&name])
            .await
            .map_err(storage_error)?
            .as_ref()
            .map(CronJob::from_row)
            .transpose()
    }

    pub async fn create(
        db: &Pool,
        input: NewJob,
        now: DateTime<Utc>,
    ) -> Result<CronJob, DomainError> {
        crate::write::capture(db)?
            .scope(async {
                let mut job = job_from_input(input, now, false).await;
                job.next_run_at = validated_next(&job, now)?;
                write(db, async |tx| {
                    insert_job(tx, &job, false)
                        .await?
                        .ok_or_else(|| missing("Cron job"))
                })
                .await
            })
            .await
    }

    pub async fn get(
        db: &Client,
        project_id: Uuid,
        selector: &str,
    ) -> Result<Option<CronJob>, DomainError> {
        let id = Uuid::parse_str(selector).ok();
        let row = db
            .query_opt(
                "SELECT * FROM cron_jobs WHERE project_id = $1 AND (id = $2 OR name = $3)
             ORDER BY (id = $2) DESC NULLS LAST LIMIT 1",
                &[&project_id, &id, &selector],
            )
            .await
            .map_err(storage_error)?;
        row.as_ref().map(CronJob::from_row).transpose()
    }

    pub async fn list(db: &Client, query: JobQuery<'_>) -> Result<Page<CronJob>, DomainError> {
        let page = PageRequest::new(query.limit, query.cursor)?;
        let rows = db
            .query(
                "SELECT * FROM cron_jobs WHERE ($1::uuid IS NULL OR project_id = $1)
               AND ($2::boolean IS NULL OR enabled = $2)
               AND ($3::boolean IS NULL OR is_system = $3)
               AND (NOT $4::boolean OR (NOT name = ANY($5::text[]) AND NOT EXISTS (
                   SELECT 1 FROM unnest($6::text[]) AS prefixes(prefix)
                   WHERE starts_with(cron_jobs.name, prefixes.prefix)
               )))
               AND ($7::timestamptz IS NULL OR (created_at, id) < ($7, $8::uuid))
             ORDER BY created_at DESC, id DESC LIMIT $9",
                &[
                    &query.project_id,
                    &query.enabled,
                    &query.is_system,
                    &query.exclude_retired,
                    &REMOVED_NAMES,
                    &RETIRED_PREFIXES,
                    &page.created_at,
                    &page.id,
                    &page.fetch_count(),
                ],
            )
            .await
            .map_err(storage_error)?;
        page.finish(rows, CronJob::from_row)
    }

    pub async fn patch(
        db: &Pool,
        project_id: Uuid,
        id: Uuid,
        patch: JobPatch,
        now: DateTime<Utc>,
    ) -> Result<CronJob, DomainError> {
        Self::patch_with_policy(db, project_id, id, patch, now, false).await
    }

    /// Agent-authorized edits must neither modify nor turn a job into a shell action.
    pub async fn patch_non_shell(
        db: &Pool,
        project_id: Uuid,
        id: Uuid,
        patch: JobPatch,
        now: DateTime<Utc>,
    ) -> Result<CronJob, DomainError> {
        Self::patch_with_policy(db, project_id, id, patch, now, true).await
    }

    async fn patch_with_policy(
        db: &Pool,
        project_id: Uuid,
        id: Uuid,
        patch: JobPatch,
        now: DateTime<Utc>,
        require_non_shell: bool,
    ) -> Result<CronJob, DomainError> {
        if patch.0.is_empty() {
            return Err(validation("No fields to update"));
        }
        write(db, async |tx| {
            let mut job = lock_job(tx, Some(project_id), id)
                .await?
                .ok_or_else(|| missing("Cron job"))?;
            if require_non_shell
                && (job.action_type == ActionType::Shell
                    || patch.0.get("action_type") == Some(&json!("shell")))
            {
                return Err(forbidden("Agent credentials cannot update shell cron jobs"));
            }
            if retired(&job.name) && patch.0.get("enabled") == Some(&Value::Bool(true)) {
                return Err(forbidden("Retired automation cannot be re-enabled"));
            }
            let mut fields = merge_patch(&mut job, patch)?;
            if fields.keys().any(|key| affects_schedule(key)) {
                fields.insert("next_run_at".to_owned(), json!(validated_next(&job, now)?));
            }
            save(tx, id, fields, now).await
        })
        .await
    }

    pub async fn toggle(
        db: &Pool,
        project_id: Uuid,
        id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<CronJob, DomainError> {
        write(db, async |tx| {
            let mut job = lock_job(tx, Some(project_id), id)
                .await?
                .ok_or_else(|| missing("Cron job"))?;
            if !job.enabled && retired(&job.name) {
                return Err(forbidden("Retired automation cannot be re-enabled"));
            }
            if job.is_system {
                return Err(forbidden("System-managed cron jobs use park or wake"));
            }
            job.enabled = !job.enabled;
            let next = if job.enabled {
                validated_next(&job, now)?
            } else {
                None
            };
            save(
                tx,
                id,
                changes([
                    ("enabled", json!(job.enabled)),
                    ("next_run_at", json!(next)),
                ]),
                now,
            )
            .await
        })
        .await
    }

    pub async fn delete(
        db: &Pool,
        project_id: Uuid,
        id: Uuid,
        files: Option<&OutputFiles>,
    ) -> Result<bool, DomainError> {
        delete_jobs(db, Selection::Job { project_id, id }, files, None)
            .await
            .map(|deleted| deleted != 0)
    }

    pub async fn park(db: &Pool, id: Uuid, now: DateTime<Utc>) -> Result<CronJob, DomainError> {
        set_system_next_run(db, id, now, false).await
    }

    pub async fn wake(db: &Pool, id: Uuid, now: DateTime<Utc>) -> Result<CronJob, DomainError> {
        set_system_next_run(db, id, now, true).await
    }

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

    pub async fn update_system_bookkeeping(
        db: &Pool,
        id: Uuid,
        patch: SystemBookkeeping,
        now: DateTime<Utc>,
    ) -> Result<CronJob, DomainError> {
        write(db, async |tx| {
            let job = lock_job(tx, None, id)
                .await?
                .ok_or_else(|| missing("Cron job"))?;
            require_system(&job)?;
            let fields = [
                ("next_run_at", patch.next_run_at.map(|value| json!(value))),
                ("last_run_at", patch.last_run_at.map(|value| json!(value))),
                ("last_status", patch.last_status.map(|value| json!(value))),
                (
                    "consecutive_failures",
                    patch.consecutive_failures.map(|value| json!(value)),
                ),
            ]
            .into_iter()
            .filter_map(|(key, value)| value.map(|value| (key.to_owned(), value)))
            .collect::<Map<_, _>>();
            if fields.is_empty() {
                return Ok(job);
            }
            save(tx, id, fields, now).await
        })
        .await
    }

    /// Remove obsolete system definitions while retaining synthesis history.
    pub async fn delete_removed_automation_jobs(
        db: &Pool,
        files: Option<&OutputFiles>,
        stop: Option<&watch::Sender<bool>>,
    ) -> Result<u64, DomainError> {
        delete_jobs(
            db,
            Selection::Query(
                "SELECT id FROM cron_jobs WHERE is_system = TRUE AND name = ANY($1::text[])
                    AND name <> 'synthesis-reports' FOR UPDATE",
                &[&REMOVED_NAMES],
            ),
            files,
            stop,
        )
        .await
    }

    /// Retire the legacy hourly schedule while keeping its run history addressable by job ID.
    pub async fn retire_code_index_prune(db: &Pool) -> Result<(), DomainError> {
        write(db, async |tx| {
            tx.execute(
                "UPDATE cron_jobs
                 SET name = $1 || id::text, enabled = FALSE, next_run_at = NULL, updated_at = now()
                 WHERE is_system AND name = 'gobby:code-index-prune'
                   AND action_type = 'handler' AND action_config->>'handler' = $2",
                &[&RETIRED_PRUNE_PREFIX, &CODE_INDEX_PRUNE_HANDLER],
            )
            .await
            .map_err(storage_error)?;
            Ok(())
        })
        .await
    }

    pub async fn disable_project_jobs(
        db: &Pool,
        project_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<Vec<CronJob>, DomainError> {
        write(db, async |tx| {
            tx.query(
                "UPDATE cron_jobs SET enabled = FALSE, next_run_at = NULL, updated_at = $2
                  WHERE project_id = $1 RETURNING *",
                &[&project_id, &now],
            )
            .await
            .map_err(storage_error)?
            .iter()
            .map(CronJob::from_row)
            .collect()
        })
        .await
    }

    pub async fn delete_project_jobs(
        db: &Pool,
        project_id: Uuid,
        ids: &[Uuid],
        files: Option<&OutputFiles>,
    ) -> Result<u64, DomainError> {
        delete_jobs(
            db,
            Selection::Query(
                "SELECT id FROM cron_jobs WHERE project_id = $1 AND id = ANY($2::uuid[]) FOR UPDATE",
                &[&project_id, &ids],
            ),
            files,
            None,
        )
        .await
    }

    pub async fn delete_system_jobs_by_prefix(
        db: &Pool,
        project_id: Uuid,
        prefix: &str,
        files: Option<&OutputFiles>,
    ) -> Result<u64, DomainError> {
        if prefix.is_empty() {
            return Err(validation("Cron job prefix must not be empty"));
        }
        delete_jobs(
            db,
            Selection::Query(
                "SELECT id FROM cron_jobs WHERE project_id = $1 AND is_system = TRUE AND starts_with(name, $2) FOR UPDATE",
                &[&project_id, &prefix],
            ),
            files,
            None,
        )
        .await
    }
}

pub(crate) async fn lock_job(
    db: &Transaction<'_>,
    project_id: Option<Uuid>,
    id: Uuid,
) -> Result<Option<CronJob>, DomainError> {
    db.query_opt("SELECT * FROM cron_jobs WHERE id = $1 AND ($2::uuid IS NULL OR project_id = $2) FOR UPDATE", &[&id, &project_id])
        .await.map_err(storage_error)?.as_ref().map(CronJob::from_row).transpose()
}

async fn insert_job(
    db: &Transaction<'_>,
    job: &CronJob,
    if_absent: bool,
) -> Result<Option<CronJob>, DomainError> {
    let conflict = if if_absent {
        "ON CONFLICT (name) DO NOTHING"
    } else {
        ""
    };
    let query = format!(
        "INSERT INTO cron_jobs (id, project_id, name, display_name, description, schedule_type,
            cron_expr, interval_seconds, run_at, timezone, action_type, action_config,
            enabled, is_system, next_run_at, created_at, updated_at)
         SELECT id, project_id, name, display_name, description, schedule_type, cron_expr,
            interval_seconds, run_at, timezone, action_type, action_config, enabled, is_system,
            next_run_at, created_at, updated_at
         FROM jsonb_populate_record(NULL::cron_jobs, $1) {conflict} RETURNING *"
    );
    let record = serde_json::to_value(job).map_err(DomainError::internal)?;
    db.query_opt(&query, &[&record])
        .await
        .map_err(storage_error)?
        .as_ref()
        .map(CronJob::from_row)
        .transpose()
}

async fn save(
    db: &Transaction<'_>,
    id: Uuid,
    mut fields: Map<String, Value>,
    now: DateTime<Utc>,
) -> Result<CronJob, DomainError> {
    fields.insert("updated_at".to_owned(), json!(now));
    let fields = Value::Object(fields);
    // The original row supplies omitted fields, including legacy SQL NULLs.
    let row = db
        .query_one(
            "UPDATE cron_jobs AS j SET (name, display_name, description, schedule_type,
           cron_expr, interval_seconds, run_at, timezone, action_type, action_config,
           enabled, next_run_at, last_run_at, last_status, consecutive_failures, updated_at) = (
             SELECT s.name, s.display_name, s.description, s.schedule_type,
                    s.cron_expr, s.interval_seconds, s.run_at, s.timezone, s.action_type,
                    s.action_config, s.enabled, s.next_run_at, s.last_run_at, s.last_status,
                    s.consecutive_failures, s.updated_at
             FROM jsonb_populate_record(j, $2) AS s)
         WHERE j.id = $1 RETURNING j.*",
            &[&id, &fields],
        )
        .await
        .map_err(storage_error)?;
    CronJob::from_row(&row)
}

async fn job_from_input(input: NewJob, now: DateTime<Utc>, is_system: bool) -> CronJob {
    let mut job = CronJob {
        id: Uuid::new_v4().to_string(),
        project_id: input.project_id.to_string(),
        name: input.name,
        display_name: clean_display_name(input.display_name),
        description: input.description,
        schedule_type: input.schedule_type,
        cron_expr: input.cron_expr,
        interval_seconds: input.interval_seconds.map(i64::from),
        run_at: input.run_at,
        timezone: resolve_new_timezone(&input.timezone).await,
        action_type: input.action_type,
        action_config: input.action_config,
        enabled: input.enabled,
        is_system,
        next_run_at: None,
        last_run_at: None,
        last_status: None,
        consecutive_failures: 0,
        created_at: now,
        updated_at: now,
    };
    normalize_interval(&mut job);
    job
}

fn merge_patch(
    job: &mut CronJob,
    JobPatch(mut fields): JobPatch,
) -> Result<Map<String, Value>, DomainError> {
    for (key, value) in &mut fields {
        if job.is_system && !(affects_schedule(key) || key == "display_name") {
            return Err(forbidden(format!(
                "System-managed cron jobs cannot edit {key}"
            )));
        }
        match key.as_str() {
            "name" => job.name = field(value, key)?,
            "display_name" => {
                job.display_name = clean_display_name(field(value, key)?);
                *value = json!(job.display_name);
            }
            "description" => job.description = field(value, key)?,
            "schedule_type" => job.schedule_type = field(value, key)?,
            "cron_expr" => job.cron_expr = field(value, key)?,
            "interval_seconds" => {
                job.interval_seconds = field::<Option<i32>>(value, key)?.map(i64::from)
            }
            "run_at" => {
                job.run_at = parse_patch_time(value)?;
                *value = json!(job.run_at);
            }
            "timezone" => job.timezone = field(value, key)?,
            "action_type" => job.action_type = field(value, key)?,
            "action_config" => job.action_config = field(value, key)?,
            "enabled" => job.enabled = field(value, key)?,
            _ => return Err(invalid_field("Unknown cron job field", key)),
        }
    }
    if normalize_interval(job)
        || (job.schedule_type == ScheduleType::Interval && fields.contains_key("interval_seconds"))
    {
        fields.insert("interval_seconds".to_owned(), json!(job.interval_seconds));
    }
    validate_definition(job)?;
    Ok(fields)
}

fn field<T: DeserializeOwned>(value: &Value, key: &str) -> Result<T, DomainError> {
    T::deserialize(value).map_err(|_| invalid_field("Invalid cron job field", key))
}

pub(crate) fn parse_patch_time(value: &Value) -> Result<Option<DateTime<Utc>>, DomainError> {
    let Some(raw): Option<String> = field(value, "run_at")? else {
        return Ok(None);
    };
    if let Ok(time) = DateTime::parse_from_rfc3339(&raw) {
        return Ok(Some(time.to_utc()));
    }
    if let Some(time) = [
        "%Y-%m-%dT%H:%M:%S%.f%z",
        "%Y-%m-%d %H:%M:%S%.f%z",
        "%Y-%m-%dT%H:%M%z",
        "%Y-%m-%d %H:%M%z",
    ]
    .into_iter()
    .find_map(|format| DateTime::parse_from_str(&raw, format).ok())
    {
        return Ok(Some(time.to_utc()));
    }
    [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ]
    .into_iter()
    .find_map(|format| {
        NaiveDateTime::parse_from_str(raw.strip_suffix('Z').unwrap_or(&raw), format).ok()
    })
    .or_else(|| {
        NaiveDate::parse_from_str(&raw, "%Y-%m-%d")
            .ok()
            .map(|date| date.and_time(NaiveTime::MIN))
    })
    .map(|time| Some(time.and_utc()))
    .ok_or_else(|| invalid_field("Invalid cron job field", "run_at"))
}

fn normalize_interval(job: &mut CronJob) -> bool {
    if job.schedule_type == ScheduleType::Interval
        && job
            .interval_seconds
            .is_some_and(|seconds| seconds < MIN_INTERVAL_SECONDS)
    {
        job.interval_seconds = Some(MIN_INTERVAL_SECONDS);
        true
    } else {
        false
    }
}

fn clean_display_name(name: Option<String>) -> Option<String> {
    name.as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

async fn resolve_new_timezone(requested: &str) -> String {
    let requested = requested.trim();
    if requested.parse::<Tz>().is_ok() {
        return requested.to_owned();
    }
    if let Ok(zone) = std::env::var("TZ") {
        let zone = zone.trim();
        if zone.parse::<Tz>().is_ok() {
            return zone.to_owned();
        }
    }
    if let Ok(target) = tokio::fs::canonicalize("/etc/localtime").await {
        let zone = target
            .components()
            .skip_while(|part| part.as_os_str() != "zoneinfo")
            .skip(1)
            .collect::<std::path::PathBuf>();
        if let Some(zone) = zone.to_str().filter(|zone| zone.parse::<Tz>().is_ok()) {
            return zone.to_owned();
        }
    }
    "UTC".to_owned()
}

fn validate_definition(job: &CronJob) -> Result<(), DomainError> {
    if job.name.trim().is_empty() {
        return Err(invalid_field("A cron job name is required", "name"));
    }
    match job.schedule_type {
        ScheduleType::Cron if !job.cron_expr.as_deref().is_some_and(valid_cron_expression) => {
            Err(invalid_field("Invalid cron expression", "cron_expr"))
        }
        ScheduleType::Interval if job.interval_seconds.is_none() => Err(invalid_field(
            "interval_seconds is required for interval schedule",
            "interval_seconds",
        )),
        ScheduleType::Once if job.run_at.is_none() => Err(invalid_field(
            "run_at is required for once schedule",
            "run_at",
        )),
        _ => Ok(()),
    }
}

fn validated_next(job: &CronJob, now: DateTime<Utc>) -> Result<Option<DateTime<Utc>>, DomainError> {
    validate_definition(job)?;
    let next = compute_next_run(&job.schedule(), now);
    require_future_if_enabled(job, next)?;
    Ok(next)
}

fn require_future_if_enabled(
    job: &CronJob,
    next: Option<DateTime<Utc>>,
) -> Result<(), DomainError> {
    if job.enabled && next.is_none() {
        return Err(validation(FUTURE_SCHEDULE_REQUIRED));
    }
    Ok(())
}

fn affects_schedule(field: &str) -> bool {
    matches!(
        field,
        "schedule_type" | "cron_expr" | "interval_seconds" | "run_at" | "timezone" | "enabled"
    )
}

pub(crate) fn retired(name: &str) -> bool {
    REMOVED_NAMES.contains(&name)
        || RETIRED_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

fn require_system(job: &CronJob) -> Result<(), DomainError> {
    if !job.is_system {
        return Err(forbidden(SYSTEM_JOB_REQUIRED));
    }
    Ok(())
}

async fn set_system_next_run(
    db: &Pool,
    id: Uuid,
    now: DateTime<Utc>,
    wake: bool,
) -> Result<CronJob, DomainError> {
    write(db, async |tx| {
        let job = lock_job(tx, None, id)
            .await?
            .ok_or_else(|| missing("Cron job"))?;
        require_system(&job)?;
        if wake && !job.enabled {
            return Ok(job);
        }
        if wake && retired(&job.name) {
            return Err(forbidden("Retired automation cannot be re-enabled"));
        }
        let next = if wake {
            compute_next_run(&job.schedule(), now)
        } else {
            None
        };
        save(tx, id, changes([("next_run_at", json!(next))]), now).await
    })
    .await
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

fn changes<const N: usize>(fields: [(&str, Value); N]) -> Map<String, Value> {
    fields
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
}

fn validation(message: impl Into<String>) -> DomainError {
    DomainError::new(Class::Validation, message)
}

fn invalid_field(message: &str, field: &str) -> DomainError {
    validation(message).with_detail(json!({"field": field}))
}

fn missing(entity: &str) -> DomainError {
    DomainError::new(Class::Missing, format!("{entity} not found"))
}

fn forbidden(message: impl Into<String>) -> DomainError {
    DomainError::new(Class::Forbidden, message)
}

pub(crate) fn storage_error(error: impl Into<TransactionError>) -> DomainError {
    let error = match error.into() {
        TransactionError::Stale(_) | TransactionError::Unfenced => return crate::write::stale(),
        TransactionError::Pool(_) => {
            return DomainError::new(Class::Unavailable, "Cron storage is unavailable");
        }
        TransactionError::DeadlinePassed => return crate::write::timed_out(),
        TransactionError::IndeterminateCommit(_) | TransactionError::IndeterminateCommitTimeout => {
            return crate::write::commit_unknown();
        }
        TransactionError::Server(error) => error,
        other => return DomainError::internal(other),
    };
    if error.code().is_some_and(|code| {
        *code == SqlState::LOCK_NOT_AVAILABLE || *code == SqlState::QUERY_CANCELED
    }) {
        return crate::write::timed_out();
    }
    match error.as_db_error().and_then(|error| error.constraint()) {
        Some("cron_jobs_name_key") => {
            DomainError::new(Class::Conflict, "Cron job name already exists")
        }
        Some("cron_jobs_project_id_fkey") => missing("Project"),
        _ => DomainError::internal(error),
    }
}

pub(crate) struct PageRequest {
    limit: usize,
    pub(crate) created_at: Option<DateTime<Utc>>,
    pub(crate) id: Option<Uuid>,
}

impl PageRequest {
    pub(crate) fn new(limit: Option<u32>, cursor: Option<&str>) -> Result<Self, DomainError> {
        let limit = limit.unwrap_or(DEFAULT_LIMIT);
        if !(1..=MAX_LIMIT).contains(&limit) {
            return Err(invalid_field("Limit must be between 1 and 200", "limit"));
        }
        let pair = cursor
            .map(|cursor| {
                decode_cursor(cursor).ok_or_else(|| invalid_field("Invalid cursor", "cursor"))
            })
            .transpose()?;
        Ok(Self {
            limit: limit as usize,
            created_at: pair.map(|(time, _)| time),
            id: pair.map(|(_, id)| id),
        })
    }

    pub(crate) fn fetch_count(&self) -> i64 {
        self.limit as i64 + 1
    }

    pub(crate) fn finish<T>(
        &self,
        mut rows: Vec<Row>,
        read: impl Fn(&Row) -> Result<T, DomainError>,
    ) -> Result<Page<T>, DomainError> {
        let next_cursor = if rows.len() > self.limit {
            rows.truncate(self.limit);
            let row = &rows[self.limit - 1];
            let time: DateTime<Utc> = row.try_get("created_at").map_err(storage_error)?;
            let id: Uuid = row.try_get("id").map_err(storage_error)?;
            let bytes = serde_json::to_vec(&(time.to_rfc3339(), id.to_string()))
                .map_err(DomainError::internal)?;
            Some(URL_SAFE_NO_PAD.encode(bytes))
        } else {
            None
        };
        Ok(Page {
            items: rows.iter().map(read).collect::<Result<_, _>>()?,
            next_cursor,
        })
    }
}

fn decode_cursor(cursor: &str) -> Option<(DateTime<Utc>, Uuid)> {
    let bytes = URL_SAFE_NO_PAD.decode(cursor).ok()?;
    let (timestamp, uuid): (&str, &str) = serde_json::from_slice(&bytes).ok()?;
    let time = DateTime::parse_from_rfc3339(timestamp).ok()?;
    let id = Uuid::parse_str(uuid).ok()?;
    (time.offset().local_minus_utc() == 0 && id.to_string() == uuid).then_some((time.to_utc(), id))
}
