use std::sync::Arc;
use std::time::Duration;

use super::step_helper_reads;
use anyhow::Result;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use gobby_workflows::condition::helpers::sessions::Reads;
use gobby_workflows::condition::helpers::{call_session_helper, call_task_helper};
use gobby_workflows::condition::rule_queries::SessionRole;
use gobby_workflows::condition::value::Value;
use gobby_workflows::condition::{Args, HelperError};
use serde_json::json;
use uuid::Uuid;

const PROJECT: Uuid = Uuid::from_u128(121);
const OTHER_PROJECT: Uuid = Uuid::from_u128(122);
/// No project has this id; the home project's name is an alternate spelling of it.
const ABSENT_PROJECT: Uuid = Uuid::from_u128(129);

fn home_project_name() -> String {
    ABSENT_PROJECT.simple().to_string().to_uppercase()
}
const MACHINE: Uuid = Uuid::from_u128(221);
const HOME_SESSION: Uuid = Uuid::from_u128(321);
const AWAY_SESSION: Uuid = Uuid::from_u128(322);
const HOME_TASK: Uuid = Uuid::from_u128(421);
const AWAY_TASK: Uuid = Uuid::from_u128(422);

/// Two connections, so a check holding one transaction while another connection is held has no
/// free slot left for a helper read.
async fn step_reads_database() -> Result<(RunDatabase, Arc<Pool>)> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = tokio::task::spawn_blocking(move || {
        let identity = schema_identity();
        start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )
    })
    .await??;
    let pool = Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-step-helper-reads-test".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?);
    let client = pool.get().await?;
    let home_name = home_project_name();
    client
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash) VALUES
                 ('00000000-0000-0000-0000-000000000001', 'step-reads@example.test',
                  'Fixture', 'fixture');
             INSERT INTO machines (id, hostname, owner_user_id) VALUES
                 ('{MACHINE}', 'step-local', '00000000-0000-0000-0000-000000000001');
             INSERT INTO projects (id, name) VALUES
                 ('{PROJECT}', '{home_name}'), ('{OTHER_PROJECT}', 'step-away');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
             VALUES
                 ('{HOME_SESSION}', '{HOME_SESSION}', '{MACHINE}', 'codex', '{PROJECT}', 1, 'active'),
                 ('{AWAY_SESSION}', '{AWAY_SESSION}', '{MACHINE}', 'codex', '{OTHER_PROJECT}', 2, 'active');
             INSERT INTO session_variables (session_id, variables) VALUES
                 ('{HOME_SESSION}', jsonb_build_object('_agent_type', 'fixture-lead'));
             INSERT INTO session_stop_signals (session_id, source, requested_at) VALUES
                 ('{HOME_SESSION}', 'fixture', now()), ('{AWAY_SESSION}', 'fixture', now());
             INSERT INTO tasks (id, project_id, seq_num, title) VALUES
                 ('{HOME_TASK}', '{PROJECT}', 40, 'home task'),
                 ('{AWAY_TASK}', '{OTHER_PROJECT}', 41, 'away task');"
        ))
        .await?;
    drop(client);
    Ok((database, pool))
}

fn args(values: &[&str]) -> Args {
    Args {
        positional: values
            .iter()
            .map(|value| Value::Str(Arc::from(*value)))
            .collect(),
        keywords: Vec::new(),
    }
}

fn verdict(answer: Option<Result<Value, HelperError>>) -> Result<bool, HelperError> {
    match answer.expect("the helper is bound") {
        Ok(Value::Bool(verdict)) => Ok(verdict),
        Ok(_) => panic!("the helper answers a bool"),
        Err(error) => Err(error),
    }
}

#[tokio::test]
async fn step_helper_reads_answer_in_the_checks_transaction_and_project() -> Result<()> {
    let (_database, pool) = step_reads_database().await?;
    let (sessions, tasks) = step_helper_reads();
    let held = pool.get().await?;
    let home = HOME_SESSION.to_string();
    let away = AWAY_SESSION.to_string();
    // Project spellings Python's uuid.UUID takes and PostgreSQL's uuid input refuses.
    let simple = PROJECT.simple().to_string();
    let refused = [
        format!("{{{{{PROJECT}}}}}"),
        format!("{}-{}", &simple[..3], &simple[3..]),
    ];
    for spelling in &refused {
        assert!(
            held.query_one("SELECT $1::text::uuid", &[spelling])
                .await
                .is_err(),
            "{spelling}"
        );
    }
    pool.transaction(None, async |txn| -> Result<(), TransactionError> {
        let mut session_reads = sessions(txn, PROJECT);
        let mut reads = Reads::new(&mut *session_reads);
        let stop = |session: &str| args(&[session]);
        assert_eq!(
            verdict(call_session_helper(&mut reads, "has_stop_signal", &stop(&home)).await),
            Ok(true)
        );
        assert_eq!(
            verdict(call_session_helper(&mut reads, "has_stop_signal", &stop(&away)).await),
            Ok(false)
        );
        assert_eq!(
            verdict(call_session_helper(&mut reads, "has_stop_signal", &stop("ghost")).await),
            Err(HelperError::Seam)
        );
        drop(reads);
        assert_eq!(
            session_reads.role(&home).await,
            Ok(SessionRole::Admitted(Some(json!("fixture-lead"))))
        );
        assert_eq!(
            session_reads.role(&away).await,
            Ok(SessionRole::Unavailable)
        );
        assert_eq!(
            session_reads
                .session(&home, None)
                .await
                .map(|record| record.map(|record| record.id)),
            Ok(Some(home.clone()))
        );
        assert_eq!(session_reads.session(&away, None).await, Ok(None));
        // A qualified reference reaches SQL with its project spelled canonically.
        for spelling in &refused {
            assert_eq!(
                session_reads
                    .session(&format!("{spelling}#1"), None)
                    .await
                    .map(|record| record.map(|record| record.id)),
                Ok(Some(home.clone())),
                "{spelling}"
            );
        }
        assert_eq!(
            session_reads
                .session(&format!("{OTHER_PROJECT}#2"), None)
                .await,
            Ok(None)
        );
        // A UUID-shaped qualifier with no matching project still falls back to the exact name
        // as written: here, the home project's name.
        assert_eq!(
            session_reads
                .session(&format!("{}#1", home_project_name()), None)
                .await
                .map(|record| record.map(|record| record.id)),
            Ok(Some(home.clone()))
        );
        assert_eq!(
            session_reads
                .session(&format!("{ABSENT_PROJECT}#1"), None)
                .await,
            Ok(None)
        );
        txn.query_one("SELECT 1", &[]).await?;

        let mut task_reads = tasks(txn, PROJECT);
        assert_eq!(
            verdict(
                call_task_helper(&mut *task_reads, "task_has_no_commits", &args(&["#40"])).await
            ),
            Ok(true)
        );
        assert_eq!(
            task_reads.task_id("#40").await,
            Ok(Some(HOME_TASK.to_string()))
        );
        assert_eq!(task_reads.task_id("#41").await, Ok(None));
        assert_eq!(task_reads.task("#41").await, Ok(None));
        assert_eq!(task_reads.task_id("ghost").await, Ok(None));
        assert_eq!(task_reads.task_id("").await, Ok(None));
        assert_eq!(task_reads.task_id("1.2").await, Ok(None));
        assert_eq!(
            task_reads.task_id("aaaa-bbbb-cccc-dddd-eeee").await,
            Ok(None)
        );
        // Forms the parser accepts reach SQL only as the canonical id.
        let home_task = HOME_TASK.to_string();
        for reference in [
            home_task.clone(),
            home_task.to_uppercase(),
            format!("urn:uuid:{home_task}"),
        ] {
            assert_eq!(
                task_reads.task_id(&reference).await,
                Ok(Some(home_task.clone())),
                "{reference}"
            );
        }
        assert_eq!(task_reads.task_id(&AWAY_TASK.to_string()).await, Ok(None));

        // No read above failed in SQL, so the transaction is still usable.
        txn.query_one("SELECT 1", &[]).await?;
        Ok(())
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn step_helper_reads_refuse_agent_definitions() -> Result<()> {
    let (_database, pool) = step_reads_database().await?;
    let (sessions, _) = step_helper_reads();
    let home = HOME_SESSION.to_string();
    pool.transaction(None, async |txn| -> Result<(), TransactionError> {
        let mut session_reads = sessions(txn, PROJECT);
        assert_eq!(
            session_reads.session_definition(&home).await,
            Err(HelperError::UnavailableReader)
        );
        assert_eq!(
            session_reads
                .named_definition("fixture-lead", Some(&PROJECT.to_string()))
                .await,
            Err(HelperError::UnavailableReader)
        );
        let mut reads = Reads::new(&mut *session_reads);
        assert_eq!(
            verdict(
                call_session_helper(
                    &mut reads,
                    "session_has_capability",
                    &args(&[&home, "fixture:write"]),
                )
                .await
            ),
            Err(HelperError::UnavailableReader)
        );
        Ok(())
    })
    .await?;
    Ok(())
}
