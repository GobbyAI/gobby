use std::collections::BTreeMap;

use anyhow::Result;
use gobby_tasks::session_refs::{TaskRefsByRole, claimed_tasks, fetch_task_refs_by_session};
use tokio_postgres::Client;
use uuid::Uuid;

mod support;

use support::{BLOCKER, CHILD, FOREIGN, FOREIGN_PROJECT, PROJECT, ROOT, with_database};

const HOME: Uuid = Uuid::from_u128(0x31000000000040008000000000000001);
const EMPTY: Uuid = Uuid::from_u128(0x31000000000040008000000000000002);
const AWAY: Uuid = Uuid::from_u128(0x31000000000040008000000000000003);
const ABSENT: Uuid = Uuid::from_u128(0x31000000000040008000000000000004);

async fn seed_session_refs(client: &Client) -> Result<()> {
    let user = "31000000-0000-4000-8000-000000000005";
    let machine = "31000000-0000-4000-8000-000000000006";
    let home = HOME.hyphenated();
    let empty = EMPTY.hyphenated();
    let away = AWAY.hyphenated();
    client
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ('{user}', 'session-refs@example.test', 'Synthetic', 'synthetic');
             INSERT INTO machines (id, hostname, owner_user_id)
             VALUES ('{machine}', 'session-refs', '{user}');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
             VALUES ('{home}', 'home', '{machine}', 'codex', '{PROJECT}', 1),
                    ('{empty}', 'empty', '{machine}', 'codex', '{PROJECT}', 2),
                    ('{away}', 'away', '{machine}', 'codex', '{FOREIGN_PROJECT}', 1);
             UPDATE tasks SET claimed_by_session_id = '{home}', created_in_session_id = '{home}'
             WHERE id = '{ROOT}';
             UPDATE tasks SET created_in_session_id = '{home}', closed_in_session_id = '{home}'
             WHERE id = '{CHILD}';
             UPDATE tasks SET claimed_by_session_id = '{away}' WHERE id = '{FOREIGN}';
             UPDATE tasks SET claimed_by_session_id = '{home}', seq_num = NULL
             WHERE id = '{BLOCKER}';
             INSERT INTO session_tasks (session_id, task_id, action, created_at)
             VALUES ('{home}', '{ROOT}', 'claimed', '2026-01-01 00:00:00+00'),
                    ('{home}', '{CHILD}', 'worked_on', '2026-01-02 00:00:00+00'),
                    ('{home}', '{ROOT}', 'closed', '2026-01-03 00:00:00+00'),
                    ('{away}', '{FOREIGN}', 'claimed', '2026-01-04 00:00:00+00');"
        ))
        .await?;
    Ok(())
}

#[test]
fn task_reference_roles_match_session_manager() -> Result<()> {
    with_database(async |client| {
        seed_session_refs(&client).await?;
        // SessionManager.fetch_task_refs_by_session includes empty and missing IDs.
        let by_role = fetch_task_refs_by_session(&client, &[HOME, EMPTY, HOME, ABSENT]).await?;
        assert_eq!(
            by_role,
            BTreeMap::from([
                (
                    HOME,
                    TaskRefsByRole {
                        claimed: vec![1],
                        created: vec![1, 2],
                        closed: vec![2],
                    },
                ),
                (EMPTY, TaskRefsByRole::default()),
                (ABSENT, TaskRefsByRole::default()),
            ])
        );
        assert!(fetch_task_refs_by_session(&client, &[]).await?.is_empty());
        Ok(())
    })
}

#[test]
fn claimed_task_ids_match_summary_context_links() -> Result<()> {
    with_database(async |client| {
        seed_session_refs(&client).await?;
        let root = Uuid::parse_str(ROOT)?;
        let child = Uuid::parse_str(CHILD)?;
        // SessionTaskManager.get_session_tasks preserves repeated and non-claim links.
        assert_eq!(claimed_tasks(&client, HOME).await?, vec![root, child, root]);
        assert!(claimed_tasks(&client, EMPTY).await?.is_empty());
        assert!(claimed_tasks(&client, ABSENT).await?.is_empty());
        Ok(())
    })
}
