#[path = "../examples/compile_stored_rules.rs"]
mod census;
mod support;

use std::net::TcpListener;
use std::process::ExitCode;
use std::sync::Arc;

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_workflows::definitions::{RuleDefinitionSource, RuleRepository};
use serde_json::{Value, json};
use uuid::Uuid;

use support::{fixture_pool, fixture_runtime, migrated_database};

const PRIVATE_TEXT: &str = "fixture-private-source";

#[test]
fn reports_each_enabled_row_and_returns_one_for_refusals() {
    let db = migrated_database().expect("census fixtures require the isolated test hub");
    let project = Uuid::from_u128(100);
    let mut client = connect_readwrite_without_grant(db.url()).expect("connect to fixture");
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'census-fixture')",
            &[&project],
        )
        .expect("seed project scope");
    client
        .execute(
            "INSERT INTO definition_revisions (domain, revision) VALUES ('rules', 42)
             ON CONFLICT (domain) DO UPDATE SET revision = EXCLUDED.revision",
            &[],
        )
        .expect("seed the rules revision");

    let valid = json!({"event":"before_tool","effects":[{"type":"block","reason":PRIVATE_TEXT}]});
    let mut invalid_pattern = valid.clone();
    invalid_pattern["effects"][0]["command_pattern"] = json!("[");
    let mut verbose = valid.clone();
    verbose["effects"][0]["command_pattern"] = json!("(?x)fixture");
    let mut invalid_condition = valid.clone();
    invalid_condition["when"] = json!("(");
    let mut invalid_template = valid.clone();
    invalid_template["effects"][0]["reason"] = json!("{{ fixture-private-source");
    let invalid_body = json!({"event":"before_tool","effects":PRIVATE_TEXT});
    let invalid_observer = json!({
        "event":"before_tool",
        "effects":[{"type":"observe","command_pattern":"["}],
    });
    for (id, scope, name, definition) in [
        (1, None, "same-name", &valid),
        (2, Some(project), "same-name", &valid),
        (3, None, "bad-pattern", &invalid_pattern),
        (4, Some(project), "verbose-pattern", &verbose),
        (5, None, "bad-condition", &invalid_condition),
        (6, None, "bad-template", &invalid_template),
        (7, None, "bad-body", &invalid_body),
        (8, None, "disabled", &valid),
        (9, None, "bad-observer", &invalid_observer),
    ] {
        client
            .execute(
                "INSERT INTO rule_definitions (id, project_id, name, definition_json, enabled)
                 VALUES ($1, $2, $3, $4::text::jsonb, $5)",
                &[
                    &Uuid::from_u128(id),
                    &scope,
                    &name,
                    &definition.to_string(),
                    &(id != 8),
                ],
            )
            .expect("seed a stored rule");
    }
    drop(client);

    {
        let runtime = fixture_runtime();
        let repo = RuleRepository::new(Arc::new(fixture_pool(db.url())));
        let revision = runtime
            .block_on(repo.revision())
            .expect("current rules revision");
        let mut output = Vec::new();
        let mut errors = Vec::new();
        let exit = census::run(Some(db.url()), &mut output, &mut errors);
        assert!(errors.is_empty());
        let output = String::from_utf8(output).expect("UTF-8 census output");
        assert!(!output.contains(PRIVATE_TEXT));
        let mut lines: Vec<Value> = output
            .lines()
            .map(|line| serde_json::from_str(line).expect("one JSON object per output line"))
            .collect();
        let summary = lines.pop();
        let expected = [
            (1, "same-name", None, None, None),
            (2, "same-name", Some(project), None, None),
            (3, "bad-pattern", None, Some("both-engine"), Some(true)),
            (
                4,
                "verbose-pattern",
                Some(project),
                Some("verbose-flag"),
                Some(true),
            ),
            (5, "bad-condition", None, Some("condition"), Some(true)),
            (6, "bad-template", None, Some("template"), Some(true)),
            (7, "bad-body", None, Some("other"), Some(false)),
            (9, "bad-observer", None, Some("both-engine"), Some(false)),
        ];
        let mut failures = Vec::new();
        for (id, name, project, refusal, still_blocks) in expected {
            let id = Uuid::from_u128(id).to_string();
            let scope = project.map_or_else(|| "global".into(), |id| id.to_string());
            let status = if refusal.is_some() {
                "refused"
            } else {
                "compiled"
            };
            let want = json!({
                "id": id, "name": name, "scope": scope, "event": "before_tool",
                "revision": revision,
                "status": status, "refusal_class": refusal, "still_blocks": still_blocks,
            });
            let found: Vec<_> = lines.iter().filter(|row| row["id"] == id).collect();
            if found.as_slice() != [&want] {
                failures.push(format!("row {name} ({id}): expected {want}, got {found:?}"));
            }
        }
        if lines.len() != expected.len() {
            failures.push(format!("expected eight enabled rows, got {}", lines.len()));
        }
        if summary != Some(json!({"total":8,"compiled":2,"refused":6})) {
            failures.push(format!(
                "expected 8 total, 2 compiled, 6 refused; got {summary:?}"
            ));
        }
        if exit != ExitCode::from(1) {
            failures.push(format!("expected exit 1 for refusals, got {exit:?}"));
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
        assert_eq!(runtime.block_on(repo.revision()), Ok(revision));
    }
}

/// A closure event has its own helper list, as rule validation and the close path use it.
#[test]
fn compiles_each_row_with_the_helpers_of_its_event() {
    let db = migrated_database().expect("census fixtures require the isolated test hub");
    let mut client = connect_readwrite_without_grant(db.url()).expect("connect to fixture");
    let rows = [
        (
            1,
            "task_close",
            "latest_attestation('validation') is None",
            None,
        ),
        (
            2,
            "task_close",
            "is_operator_tool('fixture')",
            Some("condition"),
        ),
        (3, "before_tool", "is_operator_tool('fixture')", None),
        (
            4,
            "before_tool",
            "latest_attestation('validation') is None",
            Some("condition"),
        ),
    ];
    for (id, event, when, _) in rows {
        let definition =
            json!({"event": event, "when": when, "effects": [{"type": "block", "reason": "no"}]});
        client
            .execute(
                "INSERT INTO rule_definitions (id, name, definition_json, enabled)
                 VALUES ($1, $2, $3::text::jsonb, true)",
                &[
                    &Uuid::from_u128(id),
                    &format!("row-{id}"),
                    &definition.to_string(),
                ],
            )
            .expect("seed a stored rule");
    }
    drop(client);

    let (mut output, mut errors) = (Vec::new(), Vec::new());
    let exit = census::run(Some(db.url()), &mut output, &mut errors);
    assert!(errors.is_empty());
    let output = String::from_utf8(output).expect("UTF-8 census output");
    let mut lines: Vec<Value> = output
        .lines()
        .map(|line| serde_json::from_str(line).expect("one JSON object per output line"))
        .collect();
    let summary = lines.pop();
    let found: Vec<_> = lines
        .iter()
        .map(|row| json!([row["name"], row["event"], row["refusal_class"]]))
        .collect();
    let expected: Vec<_> = rows
        .iter()
        .map(|(id, event, _, refusal)| json!([format!("row-{id}"), event, refusal]))
        .collect();
    assert_eq!(found, expected);
    assert_eq!(
        summary,
        Some(json!({"total": 4, "compiled": 2, "refused": 2}))
    );
    assert_eq!(exit, ExitCode::from(1));
}

#[test]
fn distinguishes_empty_hub_from_unreachable_hub() {
    let db = migrated_database().expect("census fixtures require the isolated test hub");
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("reserve a loopback port");
    let port = listener.local_addr().expect("get reserved port").port();
    drop(listener);
    let unreachable =
        format!("postgresql://fixture:{PRIVATE_TEXT}@127.0.0.1:{port}/fixture?connect_timeout=1");
    {
        let mut output = Vec::new();
        let mut errors = Vec::new();
        assert_eq!(
            census::run(Some(db.url()), &mut output, &mut errors),
            ExitCode::SUCCESS
        );
        assert!(errors.is_empty());
        let summary: Value = serde_json::from_slice(&output).expect("empty census summary");
        assert_eq!(summary, json!({"total":0,"compiled":0,"refused":0}));

        output.clear();
        assert_eq!(
            census::run(Some(&unreachable), &mut output, &mut errors),
            ExitCode::from(2)
        );
        assert!(output.is_empty());
        let errors = String::from_utf8(errors).expect("UTF-8 error output");
        assert!(!errors.is_empty());
        assert!(!errors.contains(PRIVATE_TEXT));
    }
}
