use std::collections::BTreeMap;

use anyhow::Result;
use gobby_tasks::session_refs::{
    FoundWorkTaskLink, TaskRefsByRole, UnclaimedFoundWorkCandidate, claimed_tasks,
    fetch_task_refs_by_session, found_work_task_links, unclaimed_found_work_candidates,
};
use serde_json::{Value, json};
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

#[test]
fn unclaimed_found_work_keeps_nullable_rows_and_observes_delegate_liveness() -> Result<()> {
    with_database(async |client| {
        seed_session_refs(&client).await?;
        client
            .batch_execute(&format!(
                r#"UPDATE sessions SET status = 'awaiting_approval' WHERE id = '{HOME}';
                   UPDATE sessions SET status = 'expired' WHERE id = '{AWAY}';
                   INSERT INTO tasks
                       (id, project_id, seq_num, title, created_in_session_id,
                        created_at, labels, delegated_to_session_id)
                   VALUES
                       (gen_random_uuid(), '{PROJECT}', 101, 'live delegate', '{EMPTY}',
                        '1970-01-01T00:00:01Z', '[]', '{HOME}'),
                       (gen_random_uuid(), '{PROJECT}', 102, 'ended delegate', '{EMPTY}',
                        '1970-01-01T00:00:01Z', '["custom",15]', '{AWAY}'),
                       (gen_random_uuid(), '{PROJECT}', NULL, 'nullable fields', '{EMPTY}',
                        '1970-01-01T00:00:01Z', NULL, NULL);"#
            ))
            .await?;
        let results = unclaimed_found_work_candidates(
            &client,
            EMPTY,
            chrono::DateTime::UNIX_EPOCH,
            &["awaiting_approval"],
        )
        .await?;
        assert_eq!(
            results,
            vec![
                UnclaimedFoundWorkCandidate {
                    seq_num: Some(102),
                    labels: json!(["custom", 15]),
                },
                UnclaimedFoundWorkCandidate {
                    seq_num: None,
                    labels: Value::Null,
                },
            ]
        );
        Ok(())
    })
}

#[test]
fn found_work_links_preserve_order_duplicates_and_nullable_fields() -> Result<()> {
    with_database(async |client| {
        seed_session_refs(&client).await?;
        client
            .batch_execute(&format!(
                r#"UPDATE tasks SET labels = '["needs-decision", 1, "custom"]',
                          closed_at = '1970-01-01T00:00:05.123456Z', closed_reason = 'fixture',
                          closed_in_session_id = '{HOME}', created_at = '1970-01-01T00:00:01Z',
                          title = 'Linked root', description = 'Validation fixture',
                          delegated_to_session_id = '{AWAY}' WHERE id = '{ROOT}';
                   UPDATE tasks SET labels = NULL, created_in_session_id = NULL,
                          closed_in_session_id = NULL, closed_at = NULL,
                          created_at = '1970-01-01T00:00:02Z', title = 'Linked child',
                          description = NULL, delegated_to_session_id = NULL WHERE id = '{CHILD}';"#
            ))
            .await?;
        let link_time = |raw| chrono::DateTime::parse_from_rfc3339(raw).map(|time| time.to_utc());
        let root = |action: &str, link_created_at| FoundWorkTaskLink {
            created_in_session_id: Some(HOME),
            closed_in_session_id: Some(HOME),
            closed_at: chrono::DateTime::from_timestamp(5, 123_456_000),
            labels: vec!["needs-decision".into(), "custom".into()],
            action: action.into(),
            link_created_at,
            created_at: chrono::DateTime::from_timestamp_secs(1).expect("fixture timestamp"),
            title: "Linked root".into(),
            description: Some("Validation fixture".into()),
            delegated_to_session_id: Some(AWAY),
        };
        let child = FoundWorkTaskLink {
            created_in_session_id: None,
            closed_in_session_id: None,
            closed_at: None,
            labels: Vec::new(),
            action: "worked_on".into(),
            link_created_at: link_time("2026-01-02T00:00:00Z")?,
            created_at: chrono::DateTime::from_timestamp_secs(2).expect("fixture timestamp"),
            title: "Linked child".into(),
            description: None,
            delegated_to_session_id: None,
        };
        assert_eq!(
            found_work_task_links(&client, HOME).await?,
            vec![
                root("closed", link_time("2026-01-03T00:00:00Z")?),
                child,
                root("claimed", link_time("2026-01-01T00:00:00Z")?),
            ]
        );
        assert!(found_work_task_links(&client, EMPTY).await?.is_empty());
        Ok(())
    })
}
