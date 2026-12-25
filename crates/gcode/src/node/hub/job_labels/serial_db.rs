use std::time::SystemTime;

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use postgres::Client;

use super::*;

const MACHINE: &str = "5d0c3e6a-8f21-4b7e-9a43-2c1f7e9b8d14";
const OTHER_MACHINE: &str = "b7e41f09-3a6d-4c25-8e1b-6f9d2a0c4e73";
const CURRENT_SIGNATURE: &str = "0123456789abcdef";
const STALE_SIGNATURE: &str = "deadbeefdeadbeef";
const NEW_LABEL_SIGNATURE: &str = "0011001100110011";

struct Fixture {
    conn: Client,
    project: String,
    other_project: String,
    _run: RunDatabase,
}

impl Fixture {
    fn new() -> anyhow::Result<Self> {
        let base = database_url_for_tests().expect("isolated DATABASE_URL");
        let guard = check_test_hub(Some(&base), &|name| std::env::var(name).ok(), None)
            .expect("guarded test hub");
        let run = start_run_database(&guard)?;
        let mut conn = connect_readwrite_without_grant(run.url())?;
        gobby_core::schema::SchemaRunner::new(&mut conn, "public")?
            .with_catalog_lock_wait(
                gobby_core::schema::SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                gobby_core::schema::SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            )
            .apply()?;
        seed_machine(&mut conn, MACHINE, "first-label@fixture.invalid")?;
        seed_machine(&mut conn, OTHER_MACHINE, "second-label@fixture.invalid")?;
        let project = seed_project(&mut conn)?;
        let other_project = seed_project(&mut conn)?;
        Ok(Self {
            conn,
            project,
            other_project,
            _run: run,
        })
    }
}

fn seed_machine(conn: &mut Client, machine_id: &str, email: &str) -> anyhow::Result<()> {
    conn.execute(
        "WITH owner AS (
            INSERT INTO users (id, email, name, password_hash)
            VALUES (gen_random_uuid(), $2, 'Fixture user', 'unused') RETURNING id
         ) INSERT INTO machines (id, hostname, owner_user_id)
           SELECT $1::text::uuid, 'labels-fixture', id FROM owner",
        &[&machine_id, &email],
    )?;
    Ok(())
}

fn seed_project(conn: &mut Client) -> anyhow::Result<String> {
    let project: String = conn
        .query_one(
            "INSERT INTO projects (id, name)
         VALUES (gen_random_uuid(), 'Labels fixture ' || gen_random_uuid()) RETURNING id::text",
            &[],
        )?
        .get(0);
    conn.execute(
        "INSERT INTO code_indexed_projects (id) VALUES ($1::text::uuid)",
        &[&project],
    )?;
    for machine_id in [MACHINE, OTHER_MACHINE] {
        conn.execute(
            "INSERT INTO code_indexed_project_states (machine_id, project_id, root_path)
             VALUES ($1::text::uuid, $2::text::uuid, '/fixture/checkout')",
            &[&machine_id, &project],
        )?;
    }
    Ok(project)
}

fn seed_community(
    conn: &mut impl GenericClient,
    machine_id: &str,
    project_id: &str,
    community_id: i32,
    member_count: i32,
    labeled_signature: Option<&str>,
    attempt_age_seconds: Option<i32>,
) -> anyhow::Result<()> {
    conn.execute(
        "INSERT INTO code_communities (
             machine_id, project_id, community_id, member_count, members, representatives,
             internal_edges, cohesion, boundary, member_signature, label_deterministic,
             label, label_source, label_candidates, labeled_signature, label_attempted_at
         ) VALUES (
             $1::text::uuid, $2::text::uuid, $3, $4,
             ARRAY(SELECT 'src/member-' || ordinal || '.rs' FROM generate_series(1, $4) AS ordinal),
             ARRAY['src/member-1.rs'], 3, 0.5, '[]'::jsonb, $5, 'Shared Purpose',
             'Shared Purpose', 'deterministic', ARRAY['Candidate Label'], $6,
             now() - make_interval(secs => $7::int)
         )",
        &[
            &machine_id,
            &project_id,
            &community_id,
            &member_count,
            &CURRENT_SIGNATURE,
            &labeled_signature,
            &attempt_age_seconds,
        ],
    )?;
    Ok(())
}

#[derive(Debug, PartialEq)]
struct LabelState {
    label: String,
    source: String,
    confidence: Option<f64>,
    model: Option<String>,
    labeled_signature: Option<String>,
    labeled_at: Option<SystemTime>,
    attempted_at: Option<SystemTime>,
}

fn label_state(
    conn: &mut impl GenericClient,
    machine_id: &str,
    project_id: &str,
    community_id: i32,
) -> anyhow::Result<LabelState> {
    let row = conn.query_one(
        "SELECT label, label_source, label_confidence, label_model, labeled_signature,
                labeled_at, label_attempted_at
           FROM code_communities
          WHERE machine_id = $1::text::uuid AND project_id = $2::text::uuid AND community_id = $3",
        &[&machine_id, &project_id, &community_id],
    )?;
    Ok(LabelState {
        label: row.get(0),
        source: row.get(1),
        confidence: row.get(2),
        model: row.get(3),
        labeled_signature: row.get(4),
        labeled_at: row.get(5),
        attempted_at: row.get(6),
    })
}

#[test]
fn pending_communities_follow_queue_scope_cooloff_and_limit() -> anyhow::Result<()> {
    let Fixture {
        mut conn,
        project,
        other_project,
        _run,
    } = Fixture::new()?;
    let mut txn = conn.transaction()?;
    // NOW() is stable in this transaction, including the exactly 300-second row.
    for (id, count, signature, attempt_age) in [
        (1, 2, None, None),
        (2, 5, Some(STALE_SIGNATURE), Some(301)),
        (3, 7, None, Some(300)),
        (4, 8, None, Some(299)),
        (5, 9, Some(CURRENT_SIGNATURE), None),
        (6, 3, None, None),
    ] {
        seed_community(
            &mut txn,
            MACHINE,
            &project,
            id,
            count,
            signature,
            attempt_age,
        )?;
    }
    seed_community(&mut txn, OTHER_MACHINE, &project, 2, 11, None, None)?;
    seed_community(&mut txn, MACHINE, &other_project, 2, 12, None, None)?;

    let pending =
        get_unlabeled_communities(&mut txn, MACHINE, &project, 2, ATTEMPT_COOLOFF_SECONDS)?;
    let ids: Vec<_> = pending.iter().map(|row| row.community_id).collect();
    assert_eq!(
        ids,
        [2, 6],
        "eligible rows ranked by member count before applying the limit"
    );
    let first = &pending[0];
    assert_eq!(first.machine_id, MACHINE);
    assert_eq!(first.project_id, project);
    assert_eq!(first.member_count, 5);
    assert_eq!(first.members.len(), 5);
    assert_eq!(first.representatives, ["src/member-1.rs"]);
    assert_eq!(first.internal_edges, 3);
    assert_eq!(first.cohesion, 0.5);
    assert!(first.boundary.is_empty());
    assert_eq!(first.member_signature, CURRENT_SIGNATURE);
    assert_eq!(first.label, "Shared Purpose");
    assert_eq!(first.label_source, LabelSource::Deterministic);
    assert_eq!(first.label_candidates, ["Candidate Label"]);
    assert_eq!(first.labeled_signature.as_deref(), Some(STALE_SIGNATURE));
    assert!(first.label_attempted_at.is_some());

    let pending = get_unlabeled_communities(&mut txn, MACHINE, &project, 10, 298)?;
    let ids: Vec<_> = pending.into_iter().map(|row| row.community_id).collect();
    assert_eq!(
        ids,
        [4, 3, 2, 6, 1],
        "custom cooloff admits recently attempted rows"
    );
    assert!(get_unlabeled_communities(&mut txn, MACHINE, &project, 0, 300)?.is_empty());
    txn.rollback()?;
    Ok(())
}

#[test]
fn label_update_requires_current_signature_and_clears_attempt() -> anyhow::Result<()> {
    let Fixture {
        mut conn,
        project,
        other_project,
        _run,
    } = Fixture::new()?;
    let mut txn = conn.transaction()?;
    let before: SystemTime = txn.query_one("SELECT now()", &[])?.get(0);
    let controls = [
        (OTHER_MACHINE, project.as_str(), 1),
        (MACHINE, other_project.as_str(), 1),
        (MACHINE, project.as_str(), 2),
    ];
    for (machine, project, id) in controls {
        seed_community(&mut txn, machine, project, id, 2, None, Some(5))?;
    }
    seed_community(&mut txn, MACHINE, &project, 1, 2, None, Some(5))?;
    let unchanged = controls
        .iter()
        .map(|&(machine, project, id)| label_state(&mut txn, machine, project, id))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let new_label = || LabelUpdate {
        label: "Model Name",
        source: LabelSource::Model,
        confidence: Some(0.75),
        model: Some("fixture-model"),
        labeled_signature: NEW_LABEL_SIGNATURE,
    };

    let updated = update_community_label(
        &mut txn,
        MACHINE,
        &project,
        1,
        CURRENT_SIGNATURE,
        new_label(),
    )?;
    assert!(updated, "the current signature admits the label update");
    let actual = label_state(&mut txn, MACHINE, &project, 1)?;
    assert_eq!(
        actual,
        LabelState {
            label: "Model Name".into(),
            source: "model".into(),
            confidence: Some(0.75),
            model: Some("fixture-model".into()),
            labeled_signature: Some(NEW_LABEL_SIGNATURE.into()),
            labeled_at: Some(before),
            attempted_at: None,
        }
    );
    assert!(!update_community_label(
        &mut txn,
        MACHINE,
        &project,
        1,
        STALE_SIGNATURE,
        new_label()
    )?);
    assert!(!update_community_label(
        &mut txn,
        MACHINE,
        &project,
        99,
        CURRENT_SIGNATURE,
        new_label()
    )?);
    assert_eq!(label_state(&mut txn, MACHINE, &project, 1)?, actual);
    for ((machine, project, id), original) in controls.into_iter().zip(unchanged) {
        assert_eq!(label_state(&mut txn, machine, project, id)?, original);
    }
    txn.rollback()?;
    Ok(())
}

#[test]
fn attempt_batch_only_stamps_current_unlabeled_rows() -> anyhow::Result<()> {
    let Fixture {
        mut conn,
        project,
        other_project,
        _run,
    } = Fixture::new()?;
    let mut txn = conn.transaction()?;
    let before: SystemTime = txn.query_one("SELECT now()", &[])?.get(0);
    let controls = [
        (OTHER_MACHINE, project.as_str(), 1),
        (MACHINE, other_project.as_str(), 1),
        (MACHINE, project.as_str(), 2),
        (MACHINE, project.as_str(), 3),
    ];
    for (machine, project, id) in controls {
        let labeled_signature = (id == 3).then_some(CURRENT_SIGNATURE);
        seed_community(
            &mut txn,
            machine,
            project,
            id,
            2,
            labeled_signature,
            Some(7),
        )?;
    }
    seed_community(&mut txn, MACHINE, &project, 1, 2, None, None)?;
    seed_community(
        &mut txn,
        MACHINE,
        &other_project,
        4,
        2,
        Some(STALE_SIGNATURE),
        None,
    )?;
    let unchanged = controls
        .iter()
        .map(|&(machine, project, id)| label_state(&mut txn, machine, project, id))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let batch = [
        (project.as_str(), 1, CURRENT_SIGNATURE),
        (project.as_str(), 2, STALE_SIGNATURE),
        (project.as_str(), 3, CURRENT_SIGNATURE),
        (other_project.as_str(), 4, CURRENT_SIGNATURE),
        (project.as_str(), 99, CURRENT_SIGNATURE),
    ];

    let count = mark_community_labels_attempted(&mut txn, MACHINE, &batch)?;
    assert_eq!(
        count, 2,
        "only the two current unlabeled communities are stamped"
    );
    let first = label_state(&mut txn, MACHINE, &project, 1)?;
    let second = label_state(&mut txn, MACHINE, &other_project, 4)?;
    assert_eq!(first.attempted_at, Some(before));
    assert_eq!(second.attempted_at, Some(before));
    assert_eq!(first.labeled_signature, None);
    assert_eq!(second.labeled_signature.as_deref(), Some(STALE_SIGNATURE));
    assert!(first.labeled_at.is_none());
    assert!(second.labeled_at.is_none());
    for ((machine, project, id), original) in controls.into_iter().zip(unchanged) {
        assert_eq!(label_state(&mut txn, machine, project, id)?, original);
    }
    assert_eq!(mark_community_labels_attempted(&mut txn, MACHINE, &[])?, 0);
    txn.rollback()?;
    Ok(())
}

#[test]
fn label_runner_persists_both_sources_stamps_rejections_and_fences_membership() -> anyhow::Result<()>
{
    use crate::node::hub::job_sync::SyncHub;

    let Fixture {
        mut conn,
        project,
        _run,
        ..
    } = Fixture::new()?;
    for id in 1..=5 {
        seed_community(&mut conn, MACHINE, &project, id, 6 - id, None, None)?;
    }
    let hub = SyncHub::new(_run.url(), MACHINE);
    let report = super::label_project(
        &hub,
        &project,
        4,
        "low",
        || true,
        |prompts| {
            assert_eq!(prompts.len(), 4);
            assert!(prompts[0].contains("member_count: 5"));
            assert!(prompts[3].contains("member_count: 2"));
            hub.with(|conn, _| {
            conn.execute(
                "UPDATE code_communities SET member_signature = $1
                  WHERE machine_id = $2::text::uuid AND project_id = $3::text::uuid AND community_id = 4",
                &[&STALE_SIGNATURE, &MACHINE, &project],
            )?;
            Ok(())
        }).unwrap();
            Some(
                [
                    "Candidate Label",
                    "Fixture Data Layer",
                    "src/member-1.rs",
                    "Shared Purpose",
                ]
                .into_iter()
                .map(|name| {
                    let payload =
                        serde_json::json!({"name": name, "rationale": "Fixture rationale"});
                    Some(payload.as_object().unwrap().clone())
                })
                .collect(),
            )
        },
    )
    .expect("run community label batch");

    assert_eq!(
        (
            report.deterministic,
            report.model,
            report.sanitation_rejected,
            report.superseded
        ),
        (1, 1, 1, 1)
    );
    let deterministic = label_state(&mut conn, MACHINE, &project, 1)?;
    assert_eq!(deterministic.label, "Candidate Label");
    assert_eq!(deterministic.source, "deterministic");
    let model = label_state(&mut conn, MACHINE, &project, 2)?;
    assert_eq!(model.label, "Fixture Data Layer");
    assert_eq!(model.source, "model");
    assert_eq!(model.model.as_deref(), Some("low"));
    assert!(
        label_state(&mut conn, MACHINE, &project, 3)?
            .attempted_at
            .is_some()
    );
    assert!(
        label_state(&mut conn, MACHINE, &project, 4)?
            .attempted_at
            .is_none()
    );
    let pending = super::get_unlabeled_communities(&mut conn, MACHINE, &project, 10, 300)?;
    assert_eq!(
        pending
            .iter()
            .map(|community| community.community_id)
            .collect::<Vec<_>>(),
        [4, 5]
    );

    let active = std::cell::Cell::new(true);
    let stopped = super::label_project(
        &hub,
        &project,
        4,
        "low",
        || active.get(),
        |prompts| {
            assert_eq!(prompts.len(), 2);
            active.set(false);
            let late =
                serde_json::json!({"name": "Late Result", "rationale": "Outside the job window"});
            Some(vec![Some(late.as_object().unwrap().clone()), None])
        },
    )
    .expect("run interrupted community label batch");
    assert_eq!(stopped.interrupted, 2);
    assert_eq!(
        label_state(&mut conn, MACHINE, &project, 4)?.label,
        "Shared Purpose"
    );
    assert!(
        label_state(&mut conn, MACHINE, &project, 5)?
            .attempted_at
            .is_none()
    );
    Ok(())
}
