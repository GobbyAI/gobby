use std::{sync::Arc, time::Duration};

use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::PoolSettings;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::write_fence::WriteFence;
use gobby_ingress::sessions::coordinator::{SessionCoordinator, register_startup};
use gobby_ingress::sessions::lookup::{BindingOrigin, bind_lookup_row};
use gobby_ingress::sessions::preparation::{PreparationEffect, PreparationOwner};
use gobby_ingress::sessions::startup_deferral::record_deferred_startup;
use gobby_sessions::model::SessionRow;
use gobby_sessions::mutate::StatusSink;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use gobby_workflows::{
    engine::driver::PassProject,
    event::{HookEventType, SessionSource},
};
use serde_json::json;
use time::OffsetDateTime;
use uuid::Uuid;

use super::*;
use crate::hook_preparation::HookPreparationOwner;

const MACHINE: &str = "7c300000-0000-4000-8000-000000000002";
const PROJECT: &str = "7c300000-0000-4000-8000-000000000003";
const FOREIGN: &str = "7c300000-0000-4000-8000-000000000004";
const THREAD: &str = "startup-registration-fixture";
/// The write fence the startup-mark writes hold arms the fixture pools with this deployment.
const DEPLOYMENT: &str = "startup-registration-deployment";

fn database() -> anyhow::Result<RunDatabase> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    anyhow::ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    let mut client = connect_readwrite_without_grant(database.url())?;
    client.batch_execute(
        "INSERT INTO users (id, email, name, password_hash) VALUES
            ('7c300000-0000-4000-8000-000000000001', 'startup-owner@example.invalid', 'Fixture', 'unused');
         INSERT INTO machines (id, owner_user_id) VALUES
            ('7c300000-0000-4000-8000-000000000002', '7c300000-0000-4000-8000-000000000001'),
            ('7c300000-0000-4000-8000-000000000004', '7c300000-0000-4000-8000-000000000001');
         INSERT INTO projects (id, name) VALUES
            ('7c300000-0000-4000-8000-000000000003', 'startup-registration-fixture');
         INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
            VALUES ('startup-registration-deployment', 1, 'synthetic');",
    )?;
    for (machine, pid, birth) in [(MACHINE, 701, 1234.5), (FOREIGN, 702, 2345.5)] {
        client.execute(
            "INSERT INTO session_startup_marks
                (machine_id, source, external_id, cli_pid, cli_create_time)
             VALUES ($1, 'codex', $2, $3, $4)",
            &[&machine, &THREAD, &pid, &birth],
        )?;
    }
    Ok(database)
}

fn event() -> HookEvent {
    HookEvent {
        event_type: HookEventType::BeforeAgent,
        session_id: THREAD.into(),
        source: SessionSource::Codex,
        timestamp: OffsetDateTime::UNIX_EPOCH,
        data: [(
            "terminal_context".into(),
            json!({"parent_pid": 2_000_000_000, "parent_create_time": 99.0}),
        )]
        .into_iter()
        .collect(),
        machine_id: Some(MACHINE.into()),
        cwd: Some("/fixture/workspace".into()),
        user_id: None,
        project_id: Some(PROJECT.into()),
        task_id: None,
        workflow_id: None,
        metadata: Default::default(),
        lifecycle: Default::default(),
    }
}

#[test]
fn startup_registration_commits_durable_pin_before_consuming_own_mark() -> anyhow::Result<()> {
    let database = database()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-hook-startup-registration-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?
            .with_fence(WriteFence::new(DEPLOYMENT, 1));
            let status: StatusSink = Arc::new(|_| {});
            let rows = HookRows::new(&pool, &status, None, Uuid::parse_str(MACHINE)?);
            let owner = HookStartupRegistration::new(&pool, &rows);
            let key = StartupKey {
                machine_id: MACHINE,
                source: SessionSource::Codex,
                external_id: THREAD,
            };
            assert_eq!(
                owner.read_mark(key).await?,
                Some(StartupMark { cli_pid: Some(701) })
            );
            let mut invalid = event();
            invalid.project_id = Some("invalid-project".into());
            assert!(
                register_startup(&owner, &invalid, EpochScope::Local, MACHINE)
                    .await
                    .is_err()
            );
            assert_eq!(
                owner.read_mark(key).await?,
                Some(StartupMark { cli_pid: Some(701) })
            );

            let binding = register_startup(&owner, &event(), EpochScope::Local, MACHINE)
                .await?
                .expect("durable owned registration");
            let row = rows
                .get(Uuid::parse_str(&binding.id)?)
                .await?
                .expect("committed session is visible to another transaction");
            let context = row.terminal_context.expect("persisted terminal context");
            assert_eq!(binding.machine_id.as_deref(), Some(MACHINE));
            assert_eq!(context["parent_pid"], 701);
            assert_eq!(context["parent_create_time"], 1234.5);
            assert_eq!(owner.read_mark(key).await?, None);

            // A later startup with the same PID has a different process birth.
            pool.get()
                .await?
                .execute(
                    "INSERT INTO session_startup_marks
                        (machine_id, source, external_id, cli_pid, cli_create_time)
                     VALUES ($1, 'codex', $2, 701, 3456.5)",
                    &[&MACHINE, &THREAD],
                )
                .await?;
            owner.delete_mark(key).await?;
            assert_eq!(
                owner.read_mark(key).await?,
                Some(StartupMark { cli_pid: Some(701) })
            );
            Ok::<(), anyhow::Error>(())
        })?;

    let mut client = connect_readwrite_without_grant(database.url())?;
    let foreign_pid: i32 = client
        .query_one(
            "SELECT cli_pid FROM session_startup_marks
             WHERE machine_id = $1 AND source = 'codex' AND external_id = $2",
            &[&FOREIGN, &THREAD],
        )?
        .get(0);
    assert_eq!(foreign_pid, 702);
    Ok(())
}

fn prepare_expired_session(kind: HookEventType) -> anyhow::Result<SessionRow> {
    let database = database()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-hook-preparation-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            let machine = Uuid::parse_str(MACHINE)?;
            let project = Uuid::parse_str(PROJECT)?;
            let id = Uuid::parse_str("7c300000-0000-4000-8000-000000000005")?;
            pool.get()
                .await?
                .execute(
                    "INSERT INTO sessions
                         (id, external_id, machine_id, source, project_id, status, terminal_context)
                     VALUES ($1, $2, $3, 'codex', $4, 'expired', $5)",
                    &[
                        &id,
                        &THREAD,
                        &machine,
                        &project,
                        &json!({"cwd": "/fixture/old"}),
                    ],
                )
                .await?;
            let status: StatusSink = Arc::new(|_| {});
            let rows = HookRows::new(&pool, &status, None, machine);
            let coordinator = SessionCoordinator::default();
            let owner = HookPreparationOwner::new(
                &pool,
                &rows,
                &coordinator,
                machine,
                PassProject::Project(project),
            );
            let mut event = event();
            event.event_type = kind;
            event
                .data
                .insert("terminal_context".into(), json!({"cwd": "/fixture/new"}));
            let scope = EpochScope::Local;
            let binding = bind_lookup_row(
                &mut event,
                scope,
                MACHINE,
                Some(BindingRow {
                    id: id.to_string(),
                    machine_id: Some(MACHINE.into()),
                    project_id: project.to_string(),
                    source: "codex".into(),
                    external_id: THREAD.into(),
                    session_type: "terminal".into(),
                    terminal_context: Some(json!({"cwd": "/fixture/old"})),
                }),
                BindingOrigin::Ordinary,
            )
            .expect("fixture owns the expired row");
            owner
                .effect(
                    &mut event,
                    scope,
                    Some(&binding),
                    PreparationEffect::BackfillTerminal,
                )
                .await?;
            owner
                .effect(
                    &mut event,
                    scope,
                    Some(&binding),
                    PreparationEffect::ReviveExpired,
                )
                .await?;
            Ok(rows.get(id).await?.expect("durable prepared row"))
        })
}

#[test]
fn preparation_activity_revives_the_bound_expired_row() -> anyhow::Result<()> {
    let row = prepare_expired_session(HookEventType::BeforeAgent)?;
    assert_eq!(row.status.as_deref(), Some("active"));
    assert_eq!(row.terminal_context, Some(json!({"cwd": "/fixture/new"})));
    Ok(())
}

#[test]
fn preparation_session_end_backfills_without_reviving() -> anyhow::Result<()> {
    let row = prepare_expired_session(HookEventType::SessionEnd)?;
    assert_eq!(row.status.as_deref(), Some("expired"));
    assert_eq!(row.terminal_context, Some(json!({"cwd": "/fixture/new"})));
    Ok(())
}

#[test]
fn preparation_rechecks_transcript_only_for_the_admitted_project() -> anyhow::Result<()> {
    let database = database()?;
    let directory = tempfile::tempdir()?;
    let folders =
        gobby_sessions::transcripts::paths::TranscriptFolders::new(directory.path(), None);
    let transcript = directory
        .path()
        .join(".codex/sessions/2026/12/17/rollout.jsonl");
    std::fs::create_dir_all(transcript.parent().expect("rollout folder"))?;
    std::fs::write(
        &transcript,
        json!({
            "type": "session_meta",
            "payload": {"id": THREAD, "originator": "codex-tui"}
        })
        .to_string(),
    )?;
    let path = transcript.to_str().expect("UTF-8 fixture path");
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-hook-transcript-recheck-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            let machine = Uuid::parse_str(MACHINE)?;
            let project = Uuid::parse_str(PROJECT)?;
            let other_project = Uuid::new_v4();
            let id = Uuid::new_v4();
            let client = pool.get().await?;
            client
                .execute(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
                     VALUES ($1, $2, $3, 'codex', $4, 'active')",
                    &[&id, &THREAD, &machine, &project],
                )
                .await?;
            client
                .execute(
                    "INSERT INTO projects (id, name) VALUES ($1, 'reassigned-transcript-fixture')",
                    &[&other_project],
                )
                .await?;
            let status: StatusSink = Arc::new(|_| {});
            let rows = HookRows::new(&pool, &status, None, machine);
            let coordinator = SessionCoordinator::default();
            let mut owner = HookPreparationOwner::new(
                &pool,
                &rows,
                &coordinator,
                machine,
                PassProject::Project(project),
            );
            owner.attach_transcript_folders(&folders);
            let mut event = event();
            event.event_type = HookEventType::BeforeTool;
            event.data.insert("transcript_path".into(), json!(path));
            let scope = EpochScope::Local;
            let binding = bind_lookup_row(
                &mut event,
                scope,
                MACHINE,
                Some(BindingRow {
                    id: id.to_string(),
                    machine_id: Some(MACHINE.into()),
                    project_id: project.to_string(),
                    source: "codex".into(),
                    external_id: THREAD.into(),
                    session_type: "terminal".into(),
                    terminal_context: None,
                }),
                BindingOrigin::Ordinary,
            )
            .expect("fixture owns the session row");
            let applied = owner
                .effect(
                    &mut event,
                    scope,
                    Some(&binding),
                    PreparationEffect::RecheckTranscript,
                )
                .await;
            let row = rows.get(id).await?.expect("admitted row");
            assert_eq!(row.transcript_path.as_deref(), Some(path));
            assert!(applied?.is_none());

            client
                .execute(
                    "UPDATE sessions SET project_id = $2, transcript_path = NULL WHERE id = $1",
                    &[&id, &other_project],
                )
                .await?;
            let refused = owner
                .effect(
                    &mut event,
                    scope,
                    Some(&binding),
                    PreparationEffect::RecheckTranscript,
                )
                .await;
            let row = rows.get(id).await?.expect("reassigned row");
            assert_eq!(row.project_id, other_project);
            assert_eq!(row.transcript_path, None);
            assert!(matches!(refused, Err(DispatchError::CallerScopeRefused)));
            Ok(())
        })
}

#[test]
fn preparation_bounds_unresolved_transcript_rechecks_per_session() -> anyhow::Result<()> {
    let database = database()?;
    let directory = tempfile::tempdir()?;
    let folders =
        gobby_sessions::transcripts::paths::TranscriptFolders::new(directory.path(), None);
    let codex_root = directory.path().join(".codex/sessions/2026/12/17");
    std::fs::create_dir_all(&codex_root)?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-hook-transcript-budget-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            let machine = Uuid::parse_str(MACHINE)?;
            let project = Uuid::parse_str(PROJECT)?;
            let status: StatusSink = Arc::new(|_| {});
            let rows = HookRows::new(&pool, &status, None, machine);
            let coordinator = SessionCoordinator::default();
            let mut owner = HookPreparationOwner::new(
                &pool,
                &rows,
                &coordinator,
                machine,
                PassProject::Project(project),
            );
            owner.attach_transcript_folders(&folders);
            let scope = EpochScope::Local;
            let client = pool.get().await?;

            for (thread, misses) in [("exhausted", 8), ("independent", 7)] {
                let id = Uuid::new_v4();
                let transcript = codex_root.join(format!("{thread}.jsonl"));
                std::fs::write(
                    &transcript,
                    json!({"type": "session_meta", "payload": {"id": thread, "originator": "fixture"}})
                        .to_string(),
                )?;
                let path = transcript.to_str().expect("UTF-8 fixture path");
                client
                    .execute(
                        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, transcript_path)
                         VALUES ($1, $2, $3, 'codex', $4, $5)",
                        &[&id, &thread, &machine, &project, &path],
                    )
                    .await?;
                let mut event = event();
                event.session_id = thread.into();
                event.event_type = HookEventType::BeforeTool;
                let binding = bind_lookup_row(
                    &mut event,
                    scope,
                    MACHINE,
                    Some(BindingRow {
                        id: id.to_string(),
                        machine_id: Some(MACHINE.into()),
                        project_id: project.to_string(),
                        source: "codex".into(),
                        external_id: THREAD.into(),
                        session_type: "terminal".into(),
                        terminal_context: None,
                    }),
                    BindingOrigin::Ordinary,
                )
                .expect("fixture owns the session row");
                let recheck = async |event: &mut HookEvent| {
                    owner
                        .effect(
                            event,
                            scope,
                            Some(&binding),
                            PreparationEffect::RecheckTranscript,
                        )
                        .await
                };

                let remove_transcript = async || {
                    client
                        .execute("UPDATE sessions SET transcript_path = NULL WHERE id = $1", &[&id])
                        .await
                };
                recheck(&mut event).await?;
                assert_eq!(rows.get(id).await?.expect("admitted row").transcript_path.as_deref(), Some(path));
                remove_transcript().await?;
                for _ in 0..misses {
                    recheck(&mut event).await?;
                }
                event.data.insert("transcript_path".into(), json!(path));
                recheck(&mut event).await?;
                let associated = rows.get(id).await?.expect("admitted row").transcript_path;
                if misses == 8 {
                    assert_eq!(
                        associated, None,
                        "the ninth unresolved delivery must not discover the transcript",
                    );
                    continue;
                }
                assert_eq!(associated.as_deref(), Some(path), "the independent session can use its eighth attempt after a usable-path delivery");

                remove_transcript().await?;
                recheck(&mut event).await?;
                assert_eq!(
                    rows.get(id).await?.expect("admitted row").transcript_path.as_deref(),
                    Some(path),
                    "a successful association must clear the exhausted budget",
                );
            }
            Ok(())
        })
}

#[cfg(unix)]
#[test]
fn preparation_replaces_a_stored_transcript_whose_folder_became_a_link() -> anyhow::Result<()> {
    let database = database()?;
    let directory = tempfile::tempdir()?;
    let folders =
        gobby_sessions::transcripts::paths::TranscriptFolders::new(directory.path(), None);
    let month = directory.path().join(".codex/sessions/2026/12");
    let record =
        json!({"type": "session_meta", "payload": {"id": THREAD, "originator": "fixture"}})
            .to_string();
    let stored = month.join("17/rollout.jsonl");
    let reported = month.join("18/rollout.jsonl");
    for transcript in [&stored, &reported] {
        std::fs::create_dir_all(transcript.parent().expect("rollout folder"))?;
        std::fs::write(transcript, &record)?;
    }
    let elsewhere = directory.path().join("elsewhere");
    std::fs::rename(month.join("17"), &elsewhere)?;
    std::os::unix::fs::symlink(&elsewhere, month.join("17"))?;
    assert!(stored.is_file(), "the stored path leads to a transcript");
    let stored = stored.to_str().expect("UTF-8 fixture path");
    let reported = reported.to_str().expect("UTF-8 fixture path");
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-hook-transcript-link-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            let machine = Uuid::parse_str(MACHINE)?;
            let project = Uuid::parse_str(PROJECT)?;
            let id = Uuid::new_v4();
            pool.get()
                .await?
                .execute(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id, transcript_path)
                     VALUES ($1, $2, $3, 'codex', $4, $5)",
                    &[&id, &THREAD, &machine, &project, &stored],
                )
                .await?;
            let status: StatusSink = Arc::new(|_| {});
            let rows = HookRows::new(&pool, &status, None, machine);
            let coordinator = SessionCoordinator::default();
            let mut owner = HookPreparationOwner::new(
                &pool,
                &rows,
                &coordinator,
                machine,
                PassProject::Project(project),
            );
            owner.attach_transcript_folders(&folders);
            let scope = EpochScope::Local;
            let mut event = event();
            event.event_type = HookEventType::BeforeTool;
            event.data.insert("transcript_path".into(), json!(reported));
            let binding = bind_lookup_row(
                &mut event,
                scope,
                MACHINE,
                Some(BindingRow {
                    id: id.to_string(),
                    machine_id: Some(MACHINE.into()),
                    project_id: project.to_string(),
                    source: "codex".into(),
                    external_id: THREAD.into(),
                    session_type: "terminal".into(),
                    terminal_context: None,
                }),
                BindingOrigin::Ordinary,
            )
            .expect("fixture owns the session row");
            owner
                .effect(
                    &mut event,
                    scope,
                    Some(&binding),
                    PreparationEffect::RecheckTranscript,
                )
                .await?;
            let row = rows.get(id).await?.expect("admitted row");
            assert_eq!(row.transcript_path.as_deref(), Some(reported));
            Ok(())
        })
}

fn mark_writer_runtime<T>(
    database: &RunDatabase,
    test: impl AsyncFnOnce(&Pool, &HookStartupRegistration<'_>, &HookRows<'_>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-startup-mark-writer-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?
            .with_fence(WriteFence::new(DEPLOYMENT, 1));
            let status: StatusSink = Arc::new(|_| {});
            let rows = HookRows::new(&pool, &status, None, Uuid::parse_str(MACHINE)?);
            let owner = HookStartupRegistration::new(&pool, &rows);
            test(&pool, &owner, &rows).await
        })
}

async fn mark_created_at(pool: &Pool, thread: &str) -> anyhow::Result<Vec<String>> {
    Ok(pool
        .get()
        .await?
        .query(
            "SELECT created_at::text FROM session_startup_marks
             WHERE machine_id = $1 AND source = 'codex' AND external_id = $2",
            &[&MACHINE, &thread],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

#[test]
fn startup_mark_write_is_unpinned_and_the_first_write_wins() -> anyhow::Result<()> {
    const FRESH: &str = "startup-mark-writer-fresh";
    const PINNED: &str = "startup-mark-writer-pinned";
    let database = database()?;
    mark_writer_runtime(&database, async |pool, owner, _rows| {
        let key = |external_id| StartupKey {
            machine_id: MACHINE,
            source: SessionSource::Codex,
            external_id,
        };
        owner.record_mark(key(FRESH)).await?;
        assert_eq!(
            owner.read_mark(key(FRESH)).await?,
            Some(StartupMark { cli_pid: None }),
            "the deferral writes an unpinned mark"
        );
        let first = mark_created_at(pool, FRESH).await?;
        assert_eq!(first.len(), 1);
        owner.record_mark(key(FRESH)).await?;
        assert_eq!(
            mark_created_at(pool, FRESH).await?,
            first,
            "a repeat keeps the first mark"
        );

        pool.get()
            .await?
            .execute(
                "INSERT INTO session_startup_marks
                    (machine_id, source, external_id, cli_pid, cli_create_time)
                 VALUES ($1, 'codex', $2, 703, 4567.5)",
                &[&MACHINE, &PINNED],
            )
            .await?;
        owner.record_mark(key(PINNED)).await?;
        assert_eq!(
            owner.read_mark(key(PINNED)).await?,
            Some(StartupMark { cli_pid: Some(703) }),
            "a later write never clears a pin"
        );
        Ok(())
    })
}

#[test]
fn a_deferred_startup_mark_is_consumed_by_its_first_registration() -> anyhow::Result<()> {
    const CHAIN: &str = "startup-mark-writer-chain";
    let database = database()?;
    mark_writer_runtime(&database, async |_pool, owner, rows| {
        let key = StartupKey {
            machine_id: MACHINE,
            source: SessionSource::Codex,
            external_id: CHAIN,
        };
        let mut start = event();
        start.event_type = HookEventType::SessionStart;
        start.session_id = CHAIN.into();
        record_deferred_startup(owner, &start, EpochScope::Local, MACHINE, None).await;
        assert_eq!(
            owner.read_mark(key).await?,
            Some(StartupMark { cli_pid: None }),
            "the deferred startup left its mark"
        );

        let mut activity = event();
        activity.session_id = CHAIN.into();
        let binding = register_startup(owner, &activity, EpochScope::Local, MACHINE)
            .await?
            .expect("the first activity registers the thread");
        let row = rows
            .get(Uuid::parse_str(&binding.id)?)
            .await?
            .expect("registered row");
        assert_eq!(row.external_id, CHAIN);
        assert_eq!(
            owner.read_mark(key).await?,
            None,
            "registration consumed the mark"
        );
        Ok(())
    })
}
