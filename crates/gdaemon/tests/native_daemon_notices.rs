use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use gobby_core::hub_identity::{system_session_external_id, system_session_id};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::admin_lifecycle::bindings::mailbox_notices;
use gobby_daemon::admin_lifecycle::ports::{Notice, NoticePort};
use gobby_daemon::lifecycle::worker_ops::WorkerOps;
use tokio::time::Instant;
use uuid::Uuid;

const MACHINE: Uuid = Uuid::from_u128(0xd5000000_0000_4000_8000_000000000001);
const IDLE: Uuid = Uuid::from_u128(0xd5000000_0000_4000_8000_000000000005);
const ACTIVE: Uuid = Uuid::from_u128(0xd5000000_0000_4000_8000_000000000006);

/// HOLD reaches every seat through its next hook, so it asks for no live wake.
#[test]
fn hold_persists_one_notice_for_each_local_live_session() -> Result<()> {
    let wakes = mailbox_notice_wakes(
        Notice::Hold,
        concat!(
            "DAEMON HOLD: a daemon restart or cutover is in progress. ",
            "gobby-sessions:get_handoff stays allowed and is required: consume a pending handoff now, ",
            "without waiting for DAEMON BACK. gobby-agents:wait_for_coordination and ",
            "gobby-agents:send_message stay allowed. Pause other task work until DAEMON BACK."
        ),
    )?;
    if let Some(wakes) = wakes {
        assert_eq!(wakes, [false, false]);
    }
    Ok(())
}

#[test]
fn back_persists_one_notice_for_each_local_live_session() -> Result<()> {
    let wakes = mailbox_notice_wakes(
        Notice::Back,
        "DAEMON BACK: the daemon is healthy. Resume task work.",
    )?;
    if let Some(wakes) = wakes {
        assert_eq!(wakes, [true, true]);
    }
    Ok(())
}

/// Sends `notice`, checks its rows and returns whether each one asks for a live wake; `None`
/// without a test hub.
fn mailbox_notice_wakes(notice: Notice, expected_text: &str) -> Result<Option<Vec<bool>>> {
    let Some(database) = crate::fixture_database::ready_database() else {
        return Ok(None);
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(async {
        let pool = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-native-daemon-notice-test".into(),
                acquire_timeout: Duration::from_secs(2),
            },
        )?);
        seed_recipients(&pool).await?;
        let (_worker, watch) = tokio::sync::watch::channel(None);
        let port = mailbox_notices(Arc::clone(&pool), MACHINE, WorkerOps::new(watch));
        port.send(notice, Instant::now() + Duration::from_secs(5))
            .await;

        let rows = pool
            .get()
            .await?
            .query(
                "SELECT from_session, to_session, content, priority,
                        COALESCE((metadata_json::jsonb ->> 'wake_requested')::boolean, false)
                 FROM inter_session_messages WHERE message_type = 'daemon_notice'
                 ORDER BY to_session",
                &[],
            )
            .await?;
        let recipients: Vec<_> = rows.iter().map(|row| row.get::<_, Uuid>(1)).collect();
        assert_eq!(recipients, [IDLE, ACTIVE], "{notice:?} mailbox recipients");
        for row in &rows {
            assert_eq!(row.get::<_, Uuid>(0), system_session_id(MACHINE));
            assert_eq!(row.get::<_, String>(2), expected_text);
            assert_eq!(row.get::<_, String>(3), "normal");
        }
        Ok(Some(rows.iter().map(|row| row.get(4)).collect()))
    });
    database.teardown()?;
    result
}

async fn seed_recipients(pool: &Pool) -> Result<()> {
    let client = pool.get().await?;
    client
        .batch_execute(
            "INSERT INTO projects (id, name)
             VALUES ('d5000000-0000-4000-8000-000000000003', 'notice-home'),
                    ('d5000000-0000-4000-8000-000000000004', 'notice-peer');
             WITH owner AS (
                INSERT INTO users (id, email, name, password_hash)
                VALUES (gen_random_uuid(), 'notice@example.test', 'Fixture owner', 'unused')
                RETURNING id
             )
             INSERT INTO machines (id, owner_user_id)
             SELECT machine.id, owner.id FROM owner CROSS JOIN (VALUES
                 ('d5000000-0000-4000-8000-000000000001'::uuid),
                 ('d5000000-0000-4000-8000-000000000002'::uuid)
             ) AS machine(id);
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
             VALUES
               ('d5000000-0000-4000-8000-000000000005', 'idle',
                'd5000000-0000-4000-8000-000000000001', 'claude',
                'd5000000-0000-4000-8000-000000000003', 1, 'idle'),
               ('d5000000-0000-4000-8000-000000000006', 'active',
                'd5000000-0000-4000-8000-000000000001', 'codex',
                'd5000000-0000-4000-8000-000000000004', 1, 'active'),
               ('d5000000-0000-4000-8000-000000000007', 'foreign',
                'd5000000-0000-4000-8000-000000000002', 'claude',
                'd5000000-0000-4000-8000-000000000003', 2, 'idle'),
               ('d5000000-0000-4000-8000-000000000008', 'closed',
                'd5000000-0000-4000-8000-000000000001', 'claude',
                'd5000000-0000-4000-8000-000000000003', 3, 'closed');",
        )
        .await?;
    client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
             VALUES ($1, $2, $3, 'system', 'd5000000-0000-4000-8000-000000000003', 4, 'active')",
            &[
                &system_session_id(MACHINE),
                &system_session_external_id(MACHINE),
                &MACHINE,
            ],
        )
        .await?;
    Ok(())
}
