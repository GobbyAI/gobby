//! SessionStart's claim-cache repair over the settled row.

use std::time::Instant;

use gobby_core::hook_ledger::{EpochScope, Ledger};

use super::*;

const SECOND: Uuid = Uuid::from_u128(408);
const FOREIGN: Uuid = Uuid::from_u128(409);
const OTHER_PROJECT: Uuid = Uuid::from_u128(410);
const TDD_SKILL: &str = "fixture-tdd-skill";

/// The session's two open claims in its own project, as a repair stores them.
fn owned_claims() -> Value {
    json!({(TASK.to_string()): "#18", (SECOND.to_string()): "#19"})
}

/// Seed two owned tasks, one more in another project, and the stored variables.
async fn seed(pool: &Pool, row: &StartRow, stored: &Value) -> anyhow::Result<()> {
    let client = pool.get().await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'other fixture')",
            &[&OTHER_PROJECT],
        )
        .await?;
    client
        .execute(
            "INSERT INTO tasks (id, project_id, title, seq_num, claimed_by_session_id, labels)
             VALUES ($1, $2, 'First task', 18, $3, '[\"tdd:required\"]'),
                    ($4, $2, 'Second task', 19, $3, '[]'),
                    ($5, $6, 'Other project task', 20, $3, '[]')",
            &[
                &TASK,
                &row.project_id,
                &row.id,
                &SECOND,
                &FOREIGN,
                &OTHER_PROJECT,
            ],
        )
        .await?;
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
            &[&row.id, stored],
        )
        .await?;
    Ok(())
}

fn ports<'a>(pool: &'a Pool, ledger: &'a Ledger) -> native::NativeSessionStartResponse<'a> {
    native::NativeSessionStartResponse {
        pool,
        profile: &LocalProfile,
        runtime: &Runtime,
        ledger,
        epoch_scope: EpochScope::Local,
        received_at: OffsetDateTime::UNIX_EPOCH,
        deadline: Instant::now() + Duration::from_secs(60),
        claim_owner: startup_claim::ClaimOwner::New("trusted-delivery-owner"),
        active_task: None,
        tdd_skill: Some(TDD_SKILL),
        observers: None,
    }
}

fn settled(row: &StartRow) -> LifecycleRow {
    LifecycleRow {
        identity: row.clone(),
        parent_id: None,
        agent_run_id: None,
        transcript_path: None,
        terminal_context: None,
        admission: RowAdmission::Live,
    }
}

async fn read_stored(pool: &Pool, row: &StartRow) -> anyhow::Result<Value> {
    Ok(pool
        .get()
        .await?
        .query_one(
            "SELECT variables FROM session_variables WHERE session_id = $1",
            &[&row.id],
        )
        .await?
        .get(0))
}

/// Build the startup context of `row` and return its rendered claims with the variables left.
async fn start(pool: &Pool, row: &StartRow) -> anyhow::Result<(Vec<(String, String)>, Value)> {
    let dir = tempfile::tempdir()?;
    let ledger = Ledger::new(dir.path().join("inbox"));
    let event = event(HookEventType::SessionStart);
    let context = ports(pool, &ledger)
        .context(&event, &settled(row), &StartMode::Resume, false)
        .await
        .map_err(|error| anyhow::anyhow!("the response was lost: {error:?}"))?;
    Ok((context.parts, read_stored(pool, row).await?))
}

/// The claim keys, the repaired skill keys a test can tell apart, and an unrelated key.
fn view(variables: &Value) -> Value {
    json!({
        "claimed": variables["claimed_tasks"],
        "task_claimed": variables["task_claimed"],
        "skills": variables["claimed_task_extra_skills"],
        "fixture": variables["fixture"],
    })
}

fn repaired() -> Value {
    json!({
        "claimed": owned_claims(),
        "task_claimed": true,
        "skills": [TDD_SKILL],
        "fixture": 42,
    })
}

fn renders_the_first_claim(parts: &[(String, String)]) -> bool {
    matches!(parts, [(kind, text)] if kind == "claimed_tasks"
        && text.contains("#18 [ready]") && !text.contains("#20"))
}

#[test]
fn session_start_repairs_a_missing_claim_cache() -> anyhow::Result<()> {
    with_database(async |pool, row| {
        let stored = json!({"_agent_context_injected": true, "fixture": 42});
        seed(pool, row, &stored).await?;
        let (parts, variables) = start(pool, row).await?;
        assert!(renders_the_first_claim(&parts), "{parts:?}");
        assert_eq!(view(&variables), repaired());
        Ok(())
    })
}

#[test]
fn session_start_repairs_a_stale_claim_cache() -> anyhow::Result<()> {
    with_database(async |pool, row| {
        let stored = json!({
            "_agent_context_injected": true,
            "fixture": 42,
            "task_claimed": true,
            "claimed_tasks": {(TASK.to_string()): "#2", (FOREIGN.to_string()): "#20"},
        });
        seed(pool, row, &stored).await?;
        let (parts, variables) = start(pool, row).await?;
        assert!(renders_the_first_claim(&parts), "{parts:?}");
        assert_eq!(view(&variables), repaired());
        Ok(())
    })
}

// A repair writes the skill keys and the active task, so their absence shows no repair ran.
#[test]
fn born_passing_session_start_leaves_a_matching_claim_cache_unwritten() -> anyhow::Result<()> {
    with_database(async |pool, row| {
        let stored = json!({
            "_agent_context_injected": true,
            "fixture": 42,
            "task_claimed": true,
            "claimed_tasks": owned_claims(),
        });
        seed(pool, row, &stored).await?;
        let (parts, variables) = start(pool, row).await?;
        assert!(renders_the_first_claim(&parts), "{parts:?}");
        assert_eq!(
            view(&variables),
            json!({
                "claimed": owned_claims(),
                "task_claimed": true,
                "skills": null,
                "fixture": 42,
            })
        );
        assert!(variables.get("active_task_id").is_none());
        Ok(())
    })
}

// The sequence outlives the refused write, so it counts the repairs that were tried.
#[test]
fn session_start_keeps_its_response_when_the_reconcile_fails() -> anyhow::Result<()> {
    with_database(async |pool, row| {
        let stored = json!({"_agent_context_injected": true, "fixture": 42});
        seed(pool, row, &stored).await?;
        let client = pool.get().await?;
        client
            .batch_execute(
                "RESET ROLE;
                 CREATE SEQUENCE claim_repairs;
                 CREATE FUNCTION refuse_claim_repair() RETURNS trigger LANGUAGE plpgsql
                 SECURITY DEFINER AS $$ BEGIN
                   IF NEW.variables->'claimed_tasks' IS DISTINCT FROM
                      OLD.variables->'claimed_tasks' THEN
                     PERFORM nextval('public.claim_repairs');
                     RAISE EXCEPTION 'fixture refuses the repair';
                   END IF;
                   RETURN NEW;
                 END $$;
                 CREATE TRIGGER refuse_claim_repair BEFORE UPDATE ON session_variables
                 FOR EACH ROW EXECUTE FUNCTION refuse_claim_repair()",
            )
            .await?;
        let (parts, variables) = start(pool, row).await?;
        let tried: (i64, bool) = {
            let row = client
                .query_one("SELECT last_value, is_called FROM claim_repairs", &[])
                .await?;
            (row.get(0), row.get(1))
        };
        assert_eq!(tried, (1, true), "one repair ran");
        assert!(renders_the_first_claim(&parts), "{parts:?}");
        assert!(variables.get("claimed_tasks").is_none());
        assert_eq!(variables["fixture"], 42);
        Ok(())
    })
}

// Another writer holds the claimed task row throughout, so no repair can finish. The response must
// still leave before the delivery's deadline; with none of it left, the repair is skipped.
#[test]
fn session_start_keeps_its_response_when_the_reconcile_outlives_its_deadline() -> anyhow::Result<()>
{
    with_database(async |pool, row| {
        let stored = json!({"_agent_context_injected": true, "fixture": 42});
        seed(pool, row, &stored).await?;
        let holder = pool.get().await?;
        holder
            .batch_execute(&format!(
                "BEGIN; SELECT 1 FROM tasks WHERE id = '{TASK}' FOR UPDATE"
            ))
            .await?;
        let dir = tempfile::tempdir()?;
        let ledger = Ledger::new(dir.path().join("inbox"));
        let event = event(HookEventType::SessionStart);
        let settled = settled(row);
        let mut seen = Vec::new();
        for (label, budget, limit) in [("waiting", 4, 4), ("expired", 0, 2)] {
            let now = Instant::now();
            let ports = native::NativeSessionStartResponse {
                deadline: now + Duration::from_secs(budget),
                ..ports(pool, &ledger)
            };
            let context = ports.context(&event, &settled, &StartMode::Resume, false);
            let limit = now + Duration::from_secs(limit);
            let rendered = match tokio::time::timeout_at(limit.into(), context).await {
                Ok(Ok(context)) => Some(renders_the_first_claim(&context.parts)),
                Ok(Err(error)) => anyhow::bail!("the response was lost: {error:?}"),
                Err(_) => None,
            };
            seen.push((label, rendered));
        }
        holder.batch_execute("ROLLBACK").await?;
        drop(holder);
        assert_eq!(seen, [("waiting", Some(true)), ("expired", Some(true))]);
        let variables = read_stored(pool, row).await?;
        assert!(variables.get("claimed_tasks").is_none());
        assert_eq!(variables["fixture"], 42);
        Ok(())
    })
}

// The delivery is admitted for another project; the verified pre-created row keeps its own, so its
// repair projects that project's claims.
#[test]
fn session_start_reconciles_a_verified_precreated_row_in_its_own_project() -> anyhow::Result<()> {
    with_database(async |pool, row| {
        let stored = json!({"_agent_context_injected": true, "fixture": 42});
        seed(pool, row, &stored).await?;
        let dir = tempfile::tempdir()?;
        let ledger = Ledger::new(dir.path().join("inbox"));
        let mut event = event(HookEventType::SessionStart);
        event.source = SessionSource::Claude;
        let delivery = LifecycleScope {
            project: OTHER_PROJECT,
            verified_precreated: Some(row.id),
            ..scope()
        };
        let settled = MaterializedStart::Ready {
            row: Box::new(settled(row)),
            mode: StartMode::Resume,
            pre_created: true,
        };
        handle_session_start(&mut event, &delivery, settled, &ports(pool, &ledger))
            .await
            .map_err(|error| anyhow::anyhow!("the response was lost: {error:?}"))?;
        let variables = read_stored(pool, row).await?;
        assert_eq!(view(&variables), repaired());
        Ok(())
    })
}
