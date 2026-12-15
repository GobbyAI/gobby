use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::Utc;
use gobby_agents::attention::{AttentionStore, AttentionTransition, RosterScope};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::json;
use tokio::sync::Notify;
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

const PROJECT: Uuid = Uuid::from_u128(101);
const OTHER_PROJECT: Uuid = Uuid::from_u128(102);
const CHILD: Uuid = Uuid::from_u128(201);
const CLAIMED: Uuid = Uuid::from_u128(202);
const OTHER_SEAT: Uuid = Uuid::from_u128(203);
const BARE: Uuid = Uuid::from_u128(204);
const ENDED: Uuid = Uuid::from_u128(205);
const RUN: Uuid = Uuid::from_u128(301);
const OTHER_RUN: Uuid = Uuid::from_u128(302);
const ENDED_RUN: Uuid = Uuid::from_u128(303);
const TASK: Uuid = Uuid::from_u128(401);
const ACTIVE_TASK: Uuid = Uuid::from_u128(402);
const FOREIGN_TASK: Uuid = Uuid::from_u128(403);
const FOREIGN_TERMINAL: Uuid = Uuid::from_u128(501);

#[derive(Default)]
struct PublicationGate {
    entered: Notify,
    release: Notify,
}

struct Fixture {
    store: Arc<AttentionStore>,
    client: Client,
    _database: RunDatabase,
}

impl Fixture {
    async fn open(gate: Option<Arc<PublicationGate>>) -> Result<Self> {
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
        let (client, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
        tokio::spawn(connection);
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-attention-roster-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        let store = AttentionStore::new(
            pool,
            || (Utc::now(), Instant::now()),
            move |_| {
                let gate = gate.clone();
                Box::pin(async move {
                    if let Some(gate) = gate {
                        gate.entered.notify_one();
                        gate.release.notified().await;
                    }
                })
            },
        );
        let user = Uuid::from_u128(1);
        let machine = Uuid::from_u128(2);
        client
            .batch_execute(&format!(
                "INSERT INTO users (id, email, name, password_hash) VALUES
                    ('{user}', 'roster@example.test', 'Fixture', 'fixture');
                 INSERT INTO machines (id, hostname, owner_user_id) VALUES
                    ('{machine}', 'roster-test', '{user}');
                 INSERT INTO projects (id, name) VALUES
                    ('{PROJECT}', 'local'), ('{OTHER_PROJECT}', 'foreign');
                 INSERT INTO sessions
                    (id, external_id, machine_id, source, project_id, status, status_line,
                     last_assistant_content) VALUES
                    ('{CHILD}', 'child', '{machine}', 'codex', '{PROJECT}', 'waiting',
                     '  explicit status  ', 'ignored'),
                    ('{CLAIMED}', 'claimed', '{machine}', 'codex', '{PROJECT}', 'idle',
                     NULL, E'first line\\n  latest line  \\n  \\n'),
                    ('{OTHER_SEAT}', 'foreign', '{machine}', 'codex', '{OTHER_PROJECT}', 'idle',
                     'foreign status', NULL),
                    ('{BARE}', 'bare', '{machine}', 'codex', '{PROJECT}', 'active', NULL, NULL),
                    ('{ENDED}', 'ended', '{machine}', 'codex', '{PROJECT}', 'expired', NULL, NULL);
                 INSERT INTO tasks (id, project_id, title, claimed_by_session_id, updated_at) VALUES
                    ('{TASK}', '{PROJECT}', 'newest claim', '{CLAIMED}', now()),
                    ('{ACTIVE_TASK}', '{PROJECT}', 'active selection', '{CLAIMED}',
                     now() - interval '1 minute'),
                    ('{FOREIGN_TASK}', '{OTHER_PROJECT}', 'foreign task', '{CHILD}', now());
                 INSERT INTO session_variables (session_id, variables) VALUES
                    ('{CLAIMED}', '{{\"active_task_id\":\"{ACTIVE_TASK}\",\"_agent_type\":\"  synthetic-role  \"}}');
                 INSERT INTO terminals
                    (id, backend, ownership, state, spawn_key, machine_id, project_id, session_id)
                    VALUES ('{FOREIGN_TERMINAL}', 'native', 'gobby', 'pending', 'fixture-spawn',
                            '{machine}', '{OTHER_PROJECT}', '{BARE}');
                 INSERT INTO agent_runs
                    (id, machine_id, parent_session_id, child_session_id, provider, prompt,
                     status, task_id, terminal_id, agent_name) VALUES
                    ('{RUN}', '{machine}', '{CLAIMED}', '{CHILD}', 'codex', 'fixture', 'running',
                     '{FOREIGN_TASK}', '{FOREIGN_TERMINAL}', '  synthetic-run  '),
                    ('{OTHER_RUN}', '{machine}', '{OTHER_SEAT}', NULL, 'codex', 'fixture', 'queued',
                     NULL, NULL, NULL),
                    ('{ENDED_RUN}', '{machine}', '{CLAIMED}', '{ENDED}', 'codex', 'fixture',
                     'completed', NULL, NULL, NULL);"
            ))
            .await?;
        Ok(Self {
            store: Arc::new(store),
            client,
            _database: database,
        })
    }
}

#[tokio::test]
async fn roster_scopes_runs_sessions_and_related_rows() -> Result<()> {
    let fixture = Fixture::open(None).await?;
    let roster = fixture.store.roster(RosterScope::Project(PROJECT)).await?;
    let ids: Vec<_> = roster.entries.iter().map(|entry| &entry.entry_id).collect();
    assert_eq!(ids, [&format!("run:{RUN}"), &format!("session:{CLAIMED}")]);
    let run = &roster.entries[0];
    assert_eq!(run.project_id, PROJECT);
    assert_eq!(run.run_id, Some(RUN));
    assert_eq!(run.session_id, Some(CHILD));
    assert_eq!(run.parent_session_id, Some(CLAIMED));
    assert_eq!(run.lifecycle_status, "waiting");
    assert!(run.task.is_none());
    assert_eq!(run.terminal_id, None);
    assert_eq!(run.definition.as_deref(), Some("synthetic-run"));
    assert_eq!(run.status_line.as_deref(), Some("  explicit status  "));
    let seat = &roster.entries[1];
    assert_eq!(seat.run_id, None);
    assert_eq!(seat.session_id, Some(CLAIMED));
    assert_eq!(seat.terminal_id, None);
    assert_eq!(seat.definition.as_deref(), Some("synthetic-role"));
    assert_eq!(seat.status_line.as_deref(), Some("latest line"));
    let task = seat.task.as_ref().expect("claimed session has a task");
    assert_eq!(task.id, ACTIVE_TASK);
    assert!(task.claimed);

    let all = fixture.store.roster(RosterScope::AllProjects).await?;
    let ids: Vec<_> = all.entries.iter().map(|entry| &entry.entry_id).collect();
    assert_eq!(
        ids,
        [
            &format!("run:{RUN}"),
            &format!("run:{OTHER_RUN}"),
            &format!("session:{CLAIMED}"),
        ]
    );
    assert_eq!(all.entries[1].project_id, OTHER_PROJECT);
    assert_eq!(all.entries[1].parent_session_id, Some(OTHER_SEAT));
    Ok(())
}

#[tokio::test]
async fn roster_reads_fresh_claims_in_the_published_cursor() -> Result<()> {
    let gate = Arc::new(PublicationGate::default());
    let fixture = Fixture::open(Some(Arc::clone(&gate))).await?;
    let scope = RosterScope::Project(PROJECT);
    let before = fixture.store.roster(scope).await?;
    let writer = Arc::clone(&fixture.store);
    let transition = tokio::spawn(async move {
        writer
            .transition(AttentionTransition {
                entry_id: &format!("session:{CLAIMED}"),
                state: Some("blocked"),
                reason: Some("question"),
                kind: Some("actionable"),
                fingerprint: Some("fixture-prompt"),
                ..AttentionTransition::default()
            })
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified()).await?;
    let read = fixture.store.roster(scope);
    tokio::pin!(read);
    let premature = tokio::select! {
        biased;
        _ = &mut read => true,
        () = std::future::ready(()) => false,
    };
    fixture
        .client
        .execute("DELETE FROM tasks WHERE id = $1", &[&ACTIVE_TASK])
        .await?;
    gate.release.notify_one();
    transition.await??;
    assert!(
        !premature,
        "roster read crossed unpublished cursor transition"
    );
    let after = tokio::time::timeout(Duration::from_secs(5), read).await??;
    assert_eq!(after.snapshot.epoch, before.snapshot.epoch);
    assert_eq!(after.snapshot.seq, before.snapshot.seq + 1);
    let state = after
        .snapshot
        .states
        .iter()
        .find(|state| state.entry_id == format!("session:{CLAIMED}"))
        .expect("the published cursor includes the committed attention state");
    assert_eq!(state.state.as_deref(), Some("blocked"));
    let seat_task = |roster: &gobby_agents::attention::AttentionRoster| {
        roster
            .entries
            .iter()
            .find(|entry| entry.session_id == Some(CLAIMED))
            .and_then(|entry| entry.task.as_ref().map(|task| task.id))
    };
    assert_eq!(seat_task(&before), Some(ACTIVE_TASK), "original claim");
    assert_eq!(seat_task(&after), Some(TASK), "fresh claim in next read");
    Ok(())
}

#[tokio::test]
async fn roster_snapshot_excludes_foreign_state_and_metadata() -> Result<()> {
    let fixture = Fixture::open(None).await?;
    fixture
        .client
        .execute(
            "UPDATE terminals SET session_id = $1 WHERE id = $2",
            &[&OTHER_SEAT, &FOREIGN_TERMINAL],
        )
        .await?;
    let child = format!("session:{CHILD}");
    let foreign_session = format!("session:{OTHER_SEAT}");
    let foreign_run = format!("run:{OTHER_RUN}");
    let ended = format!("session:{ENDED}");
    for id in [&child, &foreign_session, &foreign_run, &ended] {
        fixture
            .store
            .transition(AttentionTransition {
                entry_id: id,
                state: Some("blocked"),
                reason: Some("question"),
                kind: Some("actionable"),
                fingerprint: Some("fixture-prompt"),
                ..AttentionTransition::default()
            })
            .await?;
        fixture
            .store
            .set_metadata(id, &json!("fixture chip"), &json!(60_000))
            .await?;
    }

    let roster = fixture.store.roster(RosterScope::Project(PROJECT)).await?;
    let state_ids: Vec<_> = roster
        .snapshot
        .states
        .iter()
        .map(|row| &row.entry_id)
        .collect();
    assert_eq!(state_ids, [&child], "same-project run child fallback only");
    assert_eq!(
        roster.snapshot.metadata.keys().collect::<Vec<_>>(),
        [&child]
    );

    let other = fixture
        .store
        .roster(RosterScope::Project(OTHER_PROJECT))
        .await?;
    let state_ids: Vec<_> = other
        .snapshot
        .states
        .iter()
        .map(|row| &row.entry_id)
        .collect();
    assert_eq!(state_ids, [&foreign_run, &foreign_session]);
    assert_eq!(
        other.snapshot.metadata.keys().collect::<Vec<_>>(),
        [&foreign_run, &foreign_session]
    );
    assert_eq!(other.entries[1].terminal_id, Some(FOREIGN_TERMINAL));
    assert_eq!(other.snapshot.epoch, roster.snapshot.epoch);
    assert_eq!(other.snapshot.seq, roster.snapshot.seq);
    Ok(())
}
