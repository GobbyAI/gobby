//! The claim merge's extra-skill refresh (workflows/task_claim_projection.py:96, keys :107-110;
//! workflows/claimed_task_extra_skills.py:55-107) and its inherited active task (:77-83).
//!
//! Synthetic sessions, tasks, skill names and observers only.

use std::sync::Arc;

use gobby_core::route_family::BoxFut;
use gobby_workflows::engine::driver::RuleDriver;
use gobby_workflows::engine::native_driver::{ClaimMerge, DriverStore, HubDriverStore};
use gobby_workflows::engine::observers::{ObservationKind, ObserverResult, Observers};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::driver_cases::{Admission, Probe, event, input, step_binding, subject_with_store};
use super::lifecycle_fixtures::{ScriptedObservers, note, subject as lifecycle};
use super::{fixture_pool, fixture_runtime, migrated_database, seed_step_fixture};

const SESSION: Uuid = Uuid::from_u128(42);
const OTHER: Uuid = Uuid::from_u128(171);
const PROJECT: u128 = 45;
const DECLARED: &str = "fixture-tdd-skill";
const SKILL_KEYS: [&str; 4] = [
    "claimed_task_extra_skills",
    "unresolvable_claimed_task_extra_skills",
    "claimed_task_requires_tdd",
    "claimed_task_is_source_work",
];

/// A fixture task id that sorts by `n`.
fn task(n: u128) -> Uuid {
    Uuid::from_u128(((0xc1a1_0000 + n) << 96) | n)
}

/// One seeded task row.
struct Row {
    id: Uuid,
    owner: Option<Uuid>,
    closed: bool,
    labels: Value,
    skills: Value,
    criteria: Option<&'static str>,
    category: Option<&'static str>,
}

fn owned(id: Uuid) -> Row {
    Row {
        id,
        owner: Some(SESSION),
        closed: false,
        labels: json!([]),
        skills: json!([]),
        criteria: None,
        category: None,
    }
}

/// Seed the session, the other claimant and `rows`, then the stored variables.
async fn seed(pool: &gobby_core::postgres_pool::Pool, rows: &[Row], stored: &Value) {
    let client = pool.get().await.expect("fixture client");
    client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num) \
             VALUES ($1::text::uuid, 'claim-parity-other', $2::text::uuid, 'codex', \
             $3::text::uuid, 171)",
            &[
                &OTHER.to_string(),
                &Uuid::from_u128(44).to_string(),
                &Uuid::from_u128(PROJECT).to_string(),
            ],
        )
        .await
        .expect("seed the other claimant");
    for (seq, row) in (301..).zip(rows) {
        client
            .execute(
                "INSERT INTO tasks (id, project_id, title, claimed_by_session_id, closed_at, \
                 closed_reason, seq_num, labels, additional_skills, validation_criteria, category) \
                 VALUES ($1::text::uuid, $2::text::uuid, 'claim parity fixture', $3::text::uuid, \
                 CASE WHEN $4 THEN now() END, CASE WHEN $4 THEN 'fixture' END, $5, \
                 $6::text::jsonb, $7::text::jsonb, $8, $9)",
                &[
                    &row.id.to_string(),
                    &Uuid::from_u128(PROJECT).to_string(),
                    &row.owner.map(|owner| owner.to_string()),
                    &row.closed,
                    &seq,
                    &row.labels.to_string(),
                    &row.skills.to_string(),
                    &row.criteria,
                    &row.category,
                ],
            )
            .await
            .expect("seed a claim parity task");
    }
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables, updated_at) \
             VALUES ($1::text::uuid, $2::text::jsonb, CURRENT_TIMESTAMP)",
            &[&SESSION.to_string(), &stored.to_string()],
        )
        .await
        .expect("seed the stored variables");
}

async fn stored(pool: &gobby_core::postgres_pool::Pool) -> Map<String, Value> {
    let client = pool.get().await.expect("fixture client");
    let text: String = client
        .query_one(
            "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid",
            &[&SESSION.to_string()],
        )
        .await
        .expect("read the merged variables")
        .get(0);
    serde_json::from_str(&text).expect("decode the merged variables")
}

/// Merge a note through the hub store over the seeded rows; None without the isolated hub.
fn merged(rows: Vec<Row>, stored_vars: Value, claims: ClaimMerge) -> Option<Map<String, Value>> {
    let db = migrated_database()?;
    seed_step_fixture(db.url(), SESSION);
    let pool = fixture_pool(db.url());
    let store = HubDriverStore::new(&pool);
    Some(fixture_runtime().block_on(async {
        seed(&pool, &rows, &stored_vars).await;
        let changes = Map::from_iter([("fixture_claim_note".into(), json!("set"))]);
        store
            .merge(SESSION, &changes, &claims)
            .await
            .expect("fixture claim merge");
        stored(&pool).await
    }))
}

fn skill_keys(variables: &Map<String, Value>) -> Value {
    Value::Object(
        SKILL_KEYS
            .iter()
            .map(|key| {
                (
                    (*key).to_owned(),
                    variables.get(*key).cloned().unwrap_or(Value::Null),
                )
            })
            .collect(),
    )
}

fn reconcile(tdd_skill: Option<&str>) -> ClaimMerge {
    ClaimMerge {
        reconcile: true,
        tdd_skill: tdd_skill.map(str::to_owned),
        binding: Some(step_binding(SESSION)),
        ..ClaimMerge::default()
    }
}

// :96 over the owned claims in row order: each task's additional skills, then the declared TDD
// skill once a task needs TDD; a malformed name is unresolvable, and a held unresolvable name
// survives only while it is still an extra (:88-97). A foreign claim (also the observed id) and a
// closed one add nothing. The unrelated stored key survives.
#[test]
fn isolated_claim_merge_refreshes_the_extra_skill_keys() {
    let foreign = task(3);
    let rows = vec![
        Row {
            labels: json!(["tdd:required"]),
            skills: json!(["fixture-alpha"]),
            category: Some("Code"),
            ..owned(task(1))
        },
        Row {
            skills: json!(["fixture-beta", "Fixture Bad!", "fixture-alpha"]),
            category: Some("docs"),
            ..owned(task(2))
        },
        Row {
            owner: Some(OTHER),
            skills: json!(["fixture-foreign"]),
            category: Some("test"),
            ..owned(foreign)
        },
        Row {
            closed: true,
            skills: json!(["fixture-closed"]),
            ..owned(task(4))
        },
    ];
    let stored_vars = json!({
        "fixture_keep": "kept",
        "unresolvable_claimed_task_extra_skills": ["fixture-stale", "fixture-beta"],
    });
    let claims = ClaimMerge {
        observed_claim_task_id: Some(foreign.to_string()),
        ..reconcile(Some(DECLARED))
    };
    let Some(after) = merged(rows, stored_vars, claims) else {
        return;
    };
    assert_eq!(
        skill_keys(&after),
        json!({
            "claimed_task_extra_skills":
                ["fixture-alpha", DECLARED, "fixture-beta", "Fixture Bad!"],
            "unresolvable_claimed_task_extra_skills": ["fixture-beta", "Fixture Bad!"],
            "claimed_task_requires_tdd": true,
            "claimed_task_is_source_work": true,
        })
    );
    assert_eq!(after.get("fixture_keep"), Some(&json!("kept")));
    assert_eq!(after.get("fixture_claim_note"), Some(&json!("set")));
}

// With no claim the refresh still writes all four keys (:96), replacing held values.
#[test]
fn isolated_claim_merge_without_claims_clears_the_extra_skill_keys() {
    let stored_vars = json!({
        "claimed_task_extra_skills": ["fixture-held"],
        "unresolvable_claimed_task_extra_skills": ["fixture-held"],
        "claimed_task_requires_tdd": true,
        "claimed_task_is_source_work": true,
    });
    let Some(after) = merged(Vec::new(), stored_vars, reconcile(Some(DECLARED))) else {
        return;
    };
    assert_eq!(
        skill_keys(&after),
        json!({
            "claimed_task_extra_skills": [],
            "unresolvable_claimed_task_extra_skills": [],
            "claimed_task_requires_tdd": false,
            "claimed_task_is_source_work": false,
        })
    );
}

// claimed_task_extra_skills.py:37-52: the declared name in the criteria or the additional skills
// requires TDD and adds it; with no declared name only the label or the criteria phrases do, and
// nothing is added for them.
#[test]
fn isolated_claim_merge_resolves_tdd_against_the_declared_name() {
    let rows = || {
        vec![
            Row {
                criteria: Some("Load FIXTURE-TDD-SKILL before editing."),
                ..owned(task(11))
            },
            Row {
                labels: json!(["tdd:required"]),
                ..owned(task(12))
            },
        ]
    };
    let Some(declared) = merged(rows(), json!({}), reconcile(Some(DECLARED))) else {
        return;
    };
    assert_eq!(
        skill_keys(&declared),
        json!({
            "claimed_task_extra_skills": [DECLARED],
            "unresolvable_claimed_task_extra_skills": [],
            "claimed_task_requires_tdd": true,
            "claimed_task_is_source_work": false,
        })
    );
    let Some(undeclared) = merged(rows(), json!({}), reconcile(None)) else {
        return;
    };
    assert_eq!(
        skill_keys(&undeclared),
        json!({
            "claimed_task_extra_skills": [],
            "unresolvable_claimed_task_extra_skills": [],
            "claimed_task_requires_tdd": true,
            "claimed_task_is_source_work": false,
        })
    );
}

// :77-83: with no held claim and no selection history, an inherited id that the session still
// owns open becomes the active task. Two owned claims keep the sole-claim fallback out of it.
#[test]
fn isolated_claim_merge_adopts_the_inherited_active_task() {
    let (first, second) = (task(21), task(22));
    let inherit = |id: Uuid| ClaimMerge {
        inherited_active_task_id: Some(id.to_string()),
        ..reconcile(None)
    };
    let rows = || vec![owned(first), owned(second)];
    let Some(after) = merged(rows(), json!({}), inherit(second)) else {
        return;
    };
    assert_eq!(
        after.get("active_task_id"),
        Some(&json!(second.to_string()))
    );
    let Some(without) = merged(rows(), json!({}), reconcile(None)) else {
        return;
    };
    assert_eq!(without.get("active_task_id"), Some(&Value::Null));
}

// The inherited id is ignored when selection history exists, when claims are already held (the
// held selection stays), and when the id is foreign or closed.
#[test]
fn isolated_claim_merge_ignores_an_inherited_task_it_cannot_adopt() {
    let (first, second, foreign, closed) = (task(31), task(32), task(33), task(34));
    let rows = || {
        vec![
            owned(first),
            owned(second),
            Row {
                owner: Some(OTHER),
                ..owned(foreign)
            },
            Row {
                closed: true,
                ..owned(closed)
            },
        ]
    };
    let inherit = |id: Uuid| ClaimMerge {
        inherited_active_task_id: Some(id.to_string()),
        ..reconcile(None)
    };
    let cases = [
        (json!({"task_selection_history": []}), second, Value::Null),
        (
            json!({
                "claimed_tasks": {first.to_string(): "#301"},
                "active_task_id": first.to_string(),
            }),
            second,
            json!(first.to_string()),
        ),
        (json!({}), foreign, Value::Null),
        (json!({}), closed, Value::Null),
    ];
    for (stored_vars, inherited, expected) in cases {
        let Some(after) = merged(rows(), stored_vars.clone(), inherit(inherited)) else {
            return;
        };
        assert_eq!(
            after.get("active_task_id"),
            Some(&expected),
            "stored {stored_vars} inheriting {inherited}"
        );
    }
}

/// Scripted observers that also declare a TDD skill name, as the observer reads would.
struct Declaring {
    inner: ScriptedObservers,
    name: Option<&'static str>,
}

impl Observers for Declaring {
    fn observe<'a>(
        &'a self,
        kind: ObservationKind,
        event: &'a HookEvent,
        variables: &'a Map<String, Value>,
        session_id: Option<Uuid>,
    ) -> BoxFut<'a, ObserverResult> {
        self.inner.observe(kind, event, variables, session_id)
    }

    fn tdd_skill(&self) -> Option<String> {
        self.name.map(str::to_owned)
    }
}

/// A Stop through the native driver and lifecycle, whose observers declare `name`.
fn stop_with_declared(name: Option<&'static str>) -> Option<Map<String, Value>> {
    let db = migrated_database()?;
    seed_step_fixture(db.url(), SESSION);
    let pool = fixture_pool(db.url());
    let observers = Arc::new(Declaring {
        inner: ScriptedObservers::new([(
            ObservationKind::Interrupt,
            note("fixture_seen", json!(true)),
        )]),
        name,
    });
    let driver = subject_with_store(
        Vec::new(),
        Arc::new(Probe::default()),
        Arc::new(lifecycle(observers)),
        HubDriverStore::new(&pool),
    );
    let rows = [Row {
        labels: json!(["tdd:required"]),
        category: Some("test"),
        ..owned(task(41))
    }];
    Some(fixture_runtime().block_on(async {
        seed(&pool, &rows, &json!({})).await;
        let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
        let mut hook = event(SessionSource::Codex);
        hook.event_type = HookEventType::Stop;
        let mut admission = Admission(0);
        driver
            .evaluate(input(&mut hook, Some(SESSION), &classes, &mut admission))
            .await
            .expect("completed fixture Stop");
        stored(&pool).await
    }))
}

// The driver's merge takes the declared name from the lifecycle's observers; with none declared
// the TDD task adds nothing.
#[test]
fn isolated_stop_merge_uses_the_observers_declared_tdd_skill() {
    let Some(declared) = stop_with_declared(Some(DECLARED)) else {
        return;
    };
    assert_eq!(declared.get("fixture_seen"), Some(&json!(true)));
    assert_eq!(
        skill_keys(&declared),
        json!({
            "claimed_task_extra_skills": [DECLARED],
            "unresolvable_claimed_task_extra_skills": [],
            "claimed_task_requires_tdd": true,
            "claimed_task_is_source_work": true,
        })
    );
    let Some(undeclared) = stop_with_declared(None) else {
        return;
    };
    assert_eq!(
        skill_keys(&undeclared),
        json!({
            "claimed_task_extra_skills": [],
            "unresolvable_claimed_task_extra_skills": [],
            "claimed_task_requires_tdd": true,
            "claimed_task_is_source_work": true,
        })
    );
}
