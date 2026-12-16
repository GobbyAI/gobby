use std::collections::BTreeMap;

use anyhow::Result;
use gobby_tasks::session_refs::{
    ClaimedIsolation, FoundWorkTaskLink, IsolationKind, SessionTaskSummary, TaskRefsByRole,
    UnclaimedFoundWorkCandidate, claimed_isolations, claimed_tasks, closed_task_count,
    fetch_task_refs_by_session, found_work_task_links, latest_landed_tip, session_task_summaries,
    unclaimed_found_work_candidates,
};
use serde_json::{Value, json};
use tokio_postgres::Client;
use uuid::Uuid;

mod support;

use support::{
    BLOCKED, BLOCKED_CHILD, BLOCKER, CHILD, FOREIGN, FOREIGN_PROJECT, PROJECT, ROOT, add_edge,
    with_database,
};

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
fn closed_task_count_counts_closed_links_like_session_stats() -> Result<()> {
    with_database(async |client| {
        seed_session_refs(&client).await?;
        // _get_session_stats counts session_tasks rows with action 'closed' and no
        // project filter; tasks.closed_in_session_id is not read (CHILD has one, no link).
        assert_eq!(closed_task_count(&client, HOME).await?, 1);
        client
            .execute(
                "INSERT INTO session_tasks (session_id, task_id, action, created_at)
                 VALUES ($1, $2::text::uuid, 'closed', '2026-01-05 00:00:00+00')",
                &[&HOME, &FOREIGN],
            )
            .await?;
        assert_eq!(
            closed_task_count(&client, HOME).await?,
            2,
            "another project's task"
        );
        assert_eq!(
            closed_task_count(&client, AWAY).await?,
            0,
            "only a claimed link"
        );
        assert_eq!(closed_task_count(&client, EMPTY).await?, 0);
        assert_eq!(closed_task_count(&client, ABSENT).await?, 0);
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
fn session_task_summaries_match_summary_context_rows() -> Result<()> {
    with_database(async |client| {
        seed_session_refs(&client).await?;
        add_edge(&client, CHILD, BLOCKER).await?;
        add_edge(&client, CHILD, BLOCKED).await?;
        client
            .batch_execute(&format!(
                "INSERT INTO task_dependencies (task_id, depends_on, dep_type)
                 VALUES ('{CHILD}', '{BLOCKED_CHILD}', 'related');
                 UPDATE tasks SET description = 'First line' || chr(10) || 'second line'
                 WHERE id = '{CHILD}';
                 UPDATE tasks SET closed_at = '2026-01-05 00:00:00+00', closed_reason = 'done'
                 WHERE id = '{BLOCKER}';
                 INSERT INTO session_tasks (session_id, task_id, action, created_at)
                 VALUES ('{home}', '{BLOCKER}', 'closed', '2026-01-06 00:00:00+00');",
                home = HOME.hyphenated(),
            ))
            .await?;
        let root = || SessionTaskSummary {
            id: ROOT.parse().expect("root id"),
            seq_num: Some(1),
            title: "fox trail".into(),
            description: None,
            state: "in_progress".into(),
            blocked_by: Vec::new(),
        };
        // `_get_claimed_tasks` in src/gobby/sessions/summary_context.py prints one line per link
        // and every `blocks` edge, closed blockers included. An open blocker leaves the task open.
        assert_eq!(
            session_task_summaries(&client, HOME).await?,
            vec![
                SessionTaskSummary {
                    id: BLOCKER.parse()?,
                    seq_num: None,
                    title: "waiting prerequisite".into(),
                    description: None,
                    state: "closed".into(),
                    blocked_by: Vec::new(),
                },
                root(),
                SessionTaskSummary {
                    id: CHILD.parse()?,
                    seq_num: Some(2),
                    title: "child".into(),
                    description: Some("First line\nsecond line".into()),
                    state: "open".into(),
                    blocked_by: vec![BLOCKER.parse()?, BLOCKED.parse()?],
                },
                root(),
            ]
        );
        assert!(session_task_summaries(&client, EMPTY).await?.is_empty());
        assert!(session_task_summaries(&client, ABSENT).await?.is_empty());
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
fn session_task_summary_states_follow_python_precedence() -> Result<()> {
    with_database(async |client| {
        seed_session_refs(&client).await?;
        // `projected_task_state` in src/gobby/tasks/state_semantics.py. Each step keeps the
        // earlier ones, so each state must win over those before it.
        let claim = format!("claimed_by_session_id = '{}'", AWAY.hyphenated());
        for (change, state) in [
            ("claimed_by_session_id = NULL", "open"),
            (claim.as_str(), "in_progress"),
            ("blocked_by_merge = TRUE", "blocked"),
            (r#"labels = '["awaiting-human-review"]'"#, "needs_human"),
            (
                "hold_state = 'deferred', follow_up_at = '2026-02-01 00:00:00+00'",
                "deferred",
            ),
            ("is_escalated = TRUE", "escalated"),
            (
                "closed_at = '2026-01-05 00:00:00+00', closed_reason = 'done'",
                "closed",
            ),
        ] {
            client
                .batch_execute(&format!("UPDATE tasks SET {change} WHERE id = '{FOREIGN}'"))
                .await?;
            let states: Vec<_> = session_task_summaries(&client, AWAY)
                .await?
                .into_iter()
                .map(|task| task.state)
                .collect();
            assert_eq!(states, [state], "{change}");
        }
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

const ROOT_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const ROOT_WORKTREE: Uuid = Uuid::from_u128(0x31000000000040008000000000000011);
const CHILD_WORKTREE: Uuid = Uuid::from_u128(0x31000000000040008000000000000012);
const BLOCKER_WORKTREE: Uuid = Uuid::from_u128(0x31000000000040008000000000000013);
const FOREIGN_CLONE: Uuid = Uuid::from_u128(0x31000000000040008000000000000014);
const BLOCKED_CLONE: Uuid = Uuid::from_u128(0x31000000000040008000000000000015);

fn isolation(
    task: &str,
    project: &str,
    kind: IsolationKind,
    path: &str,
    workspace: Uuid,
    sha: Option<&str>,
) -> Result<ClaimedIsolation> {
    Ok(ClaimedIsolation {
        task_id: Uuid::parse_str(task)?,
        project_id: Uuid::parse_str(project)?,
        kind,
        path: path.into(),
        workspace_id: Some(workspace),
        base_commit_sha: sha.map(Into::into),
    })
}

/// `_resolve_isolated_workspace` walks `list_tasks(claimed_by_session_id=...)`, whose
/// default is hierarchy order: a parent before its child even when the child has the
/// higher priority, and other projects included. Plain priority order would put CHILD
/// before ROOT. Python's falsy empty strings count as absent.
#[test]
fn claimed_isolations_follow_list_tasks_hierarchy_order() -> Result<()> {
    with_database(async |client| {
        seed_session_refs(&client).await?;
        let home = HOME.hyphenated();
        let empty = EMPTY.hyphenated();
        client
            .batch_execute(&format!(
                "UPDATE tasks SET claimed_by_session_id = '{home}'
                 WHERE id IN ('{CHILD}', '{FOREIGN}');
                 UPDATE tasks SET claimed_by_session_id = '{empty}' WHERE id = '{BLOCKED}';
                 INSERT INTO task_artifacts
                    (task_id, worktree_path, worktree_id, clone_path, clone_id, base_commit_sha)
                 VALUES
                    ('{ROOT}', 'synthetic/root', '{ROOT_WORKTREE}', NULL, NULL, '{ROOT_SHA}'),
                    ('{CHILD}', 'synthetic/child', '{CHILD_WORKTREE}', NULL, NULL, ''),
                    ('{BLOCKER}', '', '{BLOCKER_WORKTREE}', NULL, NULL, NULL),
                    ('{FOREIGN}', NULL, NULL, 'synthetic/foreign', '{FOREIGN_CLONE}', NULL),
                    ('{BLOCKED}', NULL, NULL, 'synthetic/blocked', '{BLOCKED_CLONE}', NULL);"
            ))
            .await?;
        assert_eq!(
            claimed_isolations(&client, HOME).await?,
            vec![
                isolation(
                    FOREIGN,
                    FOREIGN_PROJECT,
                    IsolationKind::Clone,
                    "synthetic/foreign",
                    FOREIGN_CLONE,
                    None
                )?,
                isolation(
                    ROOT,
                    PROJECT,
                    IsolationKind::Worktree,
                    "synthetic/root",
                    ROOT_WORKTREE,
                    Some(ROOT_SHA)
                )?,
                isolation(
                    CHILD,
                    PROJECT,
                    IsolationKind::Worktree,
                    "synthetic/child",
                    CHILD_WORKTREE,
                    None
                )?,
            ],
            "hierarchy order; BLOCKER's empty path drops it; BLOCKED is another session's"
        );
        assert!(claimed_isolations(&client, AWAY).await?.is_empty());
        assert!(claimed_isolations(&client, ABSENT).await?.is_empty());
        Ok(())
    })
}

/// `list_tasks` stops at 50 before any artifact is read, so claimed tasks without a
/// checkout still spend the limit.
#[test]
fn claimed_isolations_spend_the_list_limit_before_artifacts() -> Result<()> {
    with_database(async |client| {
        seed_session_refs(&client).await?;
        let empty = EMPTY.hyphenated();
        client
            .batch_execute(&format!(
                "INSERT INTO tasks
                    (id, project_id, title, priority, claimed_by_session_id, created_at)
                 SELECT gen_random_uuid(), '{PROJECT}', 'limit filler ' || n, 0, '{empty}',
                        TIMESTAMPTZ '2026-01-01 00:00:00+00' + n * INTERVAL '1 second'
                 FROM generate_series(1, 50) AS n;
                 UPDATE tasks SET claimed_by_session_id = '{empty}' WHERE id = '{BLOCKED}';
                 INSERT INTO task_artifacts (task_id, clone_path, clone_id)
                 VALUES ('{BLOCKED}', 'synthetic/blocked', '{BLOCKED_CLONE}');"
            ))
            .await?;
        assert!(
            claimed_isolations(&client, EMPTY).await?.is_empty(),
            "fifty earlier claims without a checkout fill the page"
        );
        client
            .batch_execute("DELETE FROM tasks WHERE title = 'limit filler 50'")
            .await?;
        assert_eq!(
            claimed_isolations(&client, EMPTY)
                .await?
                .iter()
                .map(|isolation| isolation.task_id)
                .collect::<Vec<_>>(),
            vec![Uuid::parse_str(BLOCKED)?],
            "with forty-nine fillers the checkout is on the page"
        );
        Ok(())
    })
}

async fn add_receipt(
    client: &Client,
    task: &str,
    author_type: &str,
    body: &str,
    at: &str,
) -> Result<()> {
    client
        .execute(
            "INSERT INTO task_comments (id, task_id, author, author_type, body, created_at)
             VALUES (gen_random_uuid(), $1::text::uuid, 'synthetic', $2, $3,
                     $4::text::timestamptz)",
            &[&task, &author_type, &body, &at],
        )
        .await?;
    Ok(())
}

fn landing(branch: &str, tip: &str) -> String {
    json!({"kind": "landing", "facts": {"branch": branch, "landed_tip": tip}}).to_string()
}

/// `latest_landed_tip` (`tasks/close_receipts.py:136-164`): the project's close receipts
/// newest first, prefiltered on `json.dumps(branch)` (ASCII-escaped), decided by the
/// decoded `kind`, `facts.branch` and a lowercase 40-hex `facts.landed_tip`.
#[test]
fn latest_landed_tip_matches_close_receipts() -> Result<()> {
    with_database(async |client| {
        let old = "1111111111111111111111111111111111abcdef";
        let tip = "2222222222222222222222222222222222222222";
        let foreign = "3333333333333333333333333333333333333333";
        let receipt = "close_receipt";
        add_receipt(
            &client,
            ROOT,
            receipt,
            &landing("main", old),
            "2026-02-01T00:00:00Z",
        )
        .await?;
        add_receipt(
            &client,
            CHILD,
            receipt,
            &landing("main", tip),
            "2026-02-02T00:00:00Z",
        )
        .await?;
        let wrong_kind = json!({"kind": "close", "facts": {"branch": "main", "landed_tip": old}});
        let wrong_branch = json!({"kind": "landing", "facts": {"branch": "other", "note": "main"}});
        let newer_and_rejected = [
            (receipt, wrong_kind.to_string()),
            (receipt, wrong_branch.to_string()),
            (receipt, landing("main", &old.to_uppercase())),
            (receipt, landing("main", &old[..39])),
            (receipt, "not json \"main\"".to_owned()),
            (receipt, json!(["landing", "main", old]).to_string()),
            ("session", landing("main", old)),
        ];
        for (index, (author_type, body)) in newer_and_rejected.iter().enumerate() {
            let at = format!("2026-02-03T00:00:{index:02}Z");
            add_receipt(&client, ROOT, author_type, body, &at).await?;
        }
        add_receipt(
            &client,
            FOREIGN,
            receipt,
            &landing("main", foreign),
            "2026-02-04T00:00:00Z",
        )
        .await?;

        let project = Uuid::parse_str(PROJECT)?;
        let other = Uuid::parse_str(FOREIGN_PROJECT)?;
        assert_eq!(
            latest_landed_tip(&client, project, "main")
                .await?
                .as_deref(),
            Some(tip)
        );
        assert_eq!(
            latest_landed_tip(&client, other, "main").await?.as_deref(),
            Some(foreign)
        );
        assert_eq!(latest_landed_tip(&client, project, "absent").await?, None);

        // Python writes receipts with json.dumps' ASCII escapes and prefilters on the same
        // escaped text, so a newer receipt whose body carries the raw UTF-8 is never seen.
        let escaped = format!(
            r#"{{"kind": "landing", "facts": {{"branch": "caf\u00e9", "landed_tip": "{old}"}}}}"#
        );
        add_receipt(&client, ROOT, receipt, &escaped, "2026-03-01T00:00:00Z").await?;
        add_receipt(
            &client,
            ROOT,
            receipt,
            &landing("café", tip),
            "2026-03-02T00:00:00Z",
        )
        .await?;
        assert_eq!(
            latest_landed_tip(&client, project, "café")
                .await?
                .as_deref(),
            Some(old),
            "the raw UTF-8 body misses json.dumps' prefilter"
        );
        Ok(())
    })
}
