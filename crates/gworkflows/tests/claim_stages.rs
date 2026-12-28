use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use gobby_core::mcp::{ToolCaller, ToolContext, ToolRegistry};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::TransactionError;
use gobby_core::route_family::BoxFut;
use gobby_tasks::close::envelope::ForeignClosePaths;
use gobby_tasks::closure::{
    ClosureDecision, ClosureEvaluationError, ClosureEvaluator, ClosureSnapshot,
};
use gobby_tasks::mcp::{
    CloseCandidateServices, attestation_fragment, close_candidate_fragments_with_probe, compose,
};
use gobby_tasks::write::claim_transfer::{CheckoutProbe, CheckoutState, HolderEvidence};
use gobby_workflows::seams::admission::DefinitionAdmission;
use serde_json::{Value, json};
use uuid::Uuid;

mod support;
use support::{fixture_pool, fixture_runtime, migrated_database};

const TASK: &str = "10000000-0000-4000-8000-000000000001";
const PROJECT: &str = "10000000-0000-4000-8000-000000000002";
const MACHINE: &str = "20000000-0000-4000-8000-000000000001";
const FIRST: &str = "30000000-0000-4000-8000-000000000001";
const SECOND: &str = "30000000-0000-4000-8000-000000000002";
const THIRD: &str = "30000000-0000-4000-8000-000000000003";

struct CleanCheckout;

impl CheckoutProbe for CleanCheckout {
    fn holder_checkout<'a>(&'a self, _: &'a HolderEvidence) -> BoxFut<'a, CheckoutState> {
        Box::pin(async { CheckoutState::Clean })
    }
}

struct UnusedClosureServices;

impl ClosureEvaluator for UnusedClosureServices {
    fn evaluate<'a>(
        &'a self,
        _: &'a ClosureSnapshot,
        _: &'a Value,
        _: &'a [Value],
    ) -> BoxFut<'a, Result<ClosureDecision, ClosureEvaluationError>> {
        panic!("recording evidence should never call the closure evaluator")
    }
}

impl ForeignClosePaths for UnusedClosureServices {
    fn foreign_dirty<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: &'a Path,
        _: &'a BTreeSet<String>,
    ) -> BoxFut<'a, Option<BTreeSet<String>>> {
        panic!("recording evidence should never inspect paths for closure")
    }
}

fn evidence(kind: &str, key: &str) -> Value {
    json!({
        "task_id": TASK,
        "kind": kind,
        "result": "accepted",
        "summary": "Measured sample met its expected range",
        "evidence": {"measured": 7},
        "idempotency_key": key
    })
}

#[test]
fn installed_claim_stages_move_only_for_selected_evidence() {
    let Some(run) = migrated_database() else {
        return;
    };
    let mut client = connect_readwrite_without_grant(run.url()).expect("connect to fixture");
    client.batch_execute(&format!(
        "INSERT INTO projects (id, name) VALUES ('10000000-0000-4000-8000-000000000002', 'samples');
         INSERT INTO users (id, email, name, password_hash)
         VALUES ('10000000-0000-4000-8000-000000000003', 'samples@example.invalid', 'samples', 'unused');
         INSERT INTO machines (id, owner_user_id)
         VALUES ('{MACHINE}', '10000000-0000-4000-8000-000000000003');
         INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
         VALUES ('{FIRST}', 'fixture-one', '{MACHINE}', 'codex', '10000000-0000-4000-8000-000000000002', 1, 'active'),
                ('{SECOND}', 'fixture-two', '{MACHINE}', 'codex', '10000000-0000-4000-8000-000000000002', 2, 'paused'),
                ('{THIRD}', 'fixture-three', '{MACHINE}', 'codex', '10000000-0000-4000-8000-000000000002', 3, 'active');
         INSERT INTO session_variables (session_id, variables)
         VALUES ('{FIRST}', '{{\"_agent_type\":\"sample-collector\"}}'),
                ('{SECOND}', '{{\"_agent_type\":\"sample-meter\"}}'),
                ('{THIRD}', '{{\"_agent_type\":\"sample-archive\"}}');
         INSERT INTO tasks (id, project_id, title, seq_num, claimed_by_session_id)
         VALUES ('{TASK}', '10000000-0000-4000-8000-000000000002', 'Measure a sample', 1, '{FIRST}');
         INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, task_id,
                                 provider, prompt, status, created_at)
         VALUES (gen_random_uuid(), '{MACHINE}', '{FIRST}', '{SECOND}', '{TASK}', 'codex', 'Measure', 'running', now()),
                (gen_random_uuid(), '{MACHINE}', '{SECOND}', '{THIRD}', '{TASK}', 'codex', 'Archive', 'running', now());"
    )).expect("seed task and participant sessions");

    for (agent, rules, capabilities) in [
        (
            "sample-collector",
            vec!["sample-collected"],
            vec!["manage_task_claims"],
        ),
        (
            "sample-meter",
            vec!["sample-measured"],
            vec!["manage_task_claims"],
        ),
        ("sample-archive", vec![], vec![]),
    ] {
        let definition = json!({
            "name": agent,
            "prompts": {"agent": "Synthetic sample fixture."},
            "capabilities": capabilities,
            "workflows": {"rules": rules, "rule_selectors": {"include": []}},
            "task_attestation_writes": ["*"],
            "task_attestation_scope": {"own_claim_only": true}
        })
        .to_string();
        client
            .execute(
                "INSERT INTO agent_definitions (id, name, definition_json)
             VALUES (gen_random_uuid(), $1, $2::text::jsonb)",
                &[&agent, &definition],
            )
            .expect("install participant definition");
    }
    for (name, recipient) in [
        ("sample-collected", "sample-meter"),
        ("sample-measured", "sample-archive"),
    ] {
        let yaml = format!(
            "event: task_attestation\nclaim_handoff:\n  kind: {name}\n  result: accepted\n  recipient_agent: {recipient}"
        );
        let rule: Value = serde_yaml::from_str(&yaml).expect("synthetic rule YAML");
        client
            .execute(
                "INSERT INTO rule_definitions (id, name, enabled, definition_json)
             VALUES (gen_random_uuid(), $1, true, $2::text::jsonb)",
                &[&name, &rule.to_string()],
            )
            .expect("install claim rule");
    }

    let task = Uuid::parse_str(TASK).expect("fixture task UUID");
    let runtime = fixture_runtime();
    let pool = Arc::new(fixture_pool(run.url()));
    let owner = || -> String {
        runtime
            .block_on(pool.transaction(None, async |tx| {
                let row = tx
                    .query_one(
                        "SELECT claimed_by_session_id::text FROM tasks WHERE id = $1",
                        &[&task],
                    )
                    .await?;
                Ok::<_, TransactionError>(row.get(0))
            }))
            .expect("read claim owner")
    };
    let registry = |probe| {
        let services = CloseCandidateServices {
            machine: MACHINE.parse().expect("fixture machine UUID"),
            evaluator: Arc::new(UnusedClosureServices),
            ownership: Arc::new(UnusedClosureServices),
            admission: Arc::new(DefinitionAdmission),
            publisher: None,
        };
        let mut fragments =
            close_candidate_fragments_with_probe(Arc::clone(&pool), services, probe);
        fragments.push(attestation_fragment(Arc::clone(&pool)));
        ToolRegistry::new(compose(fragments)).expect("register the dormant close candidate")
    };
    let candidate = registry(Some(Arc::new(CleanCheckout)));
    let ordinary = registry(None);
    let call = |registry: &ToolRegistry, tool: &str, caller: &str, submission| {
        let context = ToolContext {
            session_id: Some(caller.into()),
            project_id: Some(PROJECT.into()),
            machine_id: Some(MACHINE.into()),
            caller: Some(ToolCaller::Session {
                session_id: caller.into(),
                project_id: PROJECT.into(),
                user_id: None,
            }),
            ..Default::default()
        };
        runtime
            .block_on(registry.call("gobby-tasks", tool, context, submission))
            .expect("attestation tool response")
    };
    let record = |registry: &ToolRegistry, caller: &str, submission| {
        call(registry, "record_attestation", caller, submission)
    };

    let unmatched = record(&ordinary, FIRST, evidence("sample-measured", "unselected"));
    assert_eq!(unmatched["created"], true, "{unmatched}");
    assert_eq!(owner(), FIRST);

    let first_evidence = evidence("sample-collected", "first");
    let missing = record(&candidate, FIRST, first_evidence.clone());
    assert_eq!(
        missing["error"],
        "no active task-bound recipient matches the claim handoff"
    );
    assert_eq!(owner(), FIRST);
    client
        .execute(
            "UPDATE sessions SET status = 'active' WHERE id = $1",
            &[&Uuid::parse_str(SECOND).expect("fixture recipient UUID")],
        )
        .expect("activate recipient");

    let third = Uuid::parse_str(THIRD).expect("fixture recipient UUID");
    let set_definition =
        "UPDATE session_variables SET variables = $1::text::jsonb WHERE session_id = $2";
    client
        .execute(
            set_definition,
            &[&r#"{"_agent_type":"sample-meter"}"#, &third],
        )
        .expect("configure a second matching recipient");
    let ambiguous = record(&candidate, FIRST, first_evidence.clone());
    assert_eq!(
        ambiguous["error"],
        "multiple active recipients match the claim handoff"
    );
    assert_eq!(owner(), FIRST);
    client
        .execute(
            set_definition,
            &[&r#"{"_agent_type":"sample-archive"}"#, &third],
        )
        .expect("restore the final recipient definition");

    let first = record(&candidate, FIRST, first_evidence.clone());
    assert_eq!(first["created"], true, "{first}");
    assert_eq!(owner(), SECOND);

    let competing = record(&candidate, FIRST, evidence("sample-collected", "competing"));
    assert!(competing["error"].is_string(), "{competing}");
    assert_eq!(owner(), SECOND);

    let second = record(&candidate, SECOND, evidence("sample-measured", "second"));
    assert_eq!(second["created"], true, "{second}");
    assert_eq!(owner(), THIRD);

    let replay = record(&ordinary, FIRST, first_evidence);
    assert_eq!(replay, json!({"record": first["record"], "created": false}));
    assert_eq!(owner(), THIRD);

    let history = call(
        &ordinary,
        "list_attestations",
        THIRD,
        json!({"task_id": TASK}),
    );
    let transfers: i64 = client.query_one(
            "SELECT count(*) FROM task_lifecycle_events WHERE task_id = $1 AND to_state = 'claim:handed_off'",
            &[&task],
    ).expect("read committed transfers").get(0);
    assert_eq!(
        history["attestations"],
        json!([unmatched["record"], first["record"], second["record"]])
    );
    assert_eq!(transfers, 2);
}
