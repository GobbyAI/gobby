use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};

use gobby_assets::BUNDLED;
use gobby_core::postgres_pool::Pool;
use gobby_templates::agent_model::{FileCheckError, check_yaml};
use gobby_templates::sync::rules::{RuleFile, RuleScan, sync_bundled_rules, sync_embedded_rules};
use gobby_templates::sync::variables::sync_embedded_variables;
use gobby_workflows::definitions::RuleDefinitionBody;
use serde_json::{Value, json};

mod support;
use support::{fixture_pool, fixture_runtime, migrated_database};

const RULE_ROWS: &str = "SELECT name, (to_jsonb(r) - 'id' - 'created_at' - 'updated_at')::text
                        FROM rule_definitions r WHERE deleted_at IS NULL";
const VARIABLE_ROWS: &str = "SELECT name, (to_jsonb(v) - 'id' - 'created_at' - 'updated_at')::text
                            FROM session_variable_defaults v WHERE deleted_at IS NULL";

// Use the existing Python publication paths on a separate migrated database.
const PYTHON_SYNC: &str = r#"
import json
import sys
from pathlib import Path
from tempfile import TemporaryDirectory

from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.workflows.sync_rules import sync_bundled_rules
from gobby.workflows.sync_variables import sync_bundled_variables

request = json.load(sys.stdin)
db = PostgresHubDatabase(request['url'])
try:
    if request['files'] is None:
        workflows = Path('src/gobby/install/shared/workflows')
        result = {'rules': sync_bundled_rules(db, workflows / 'rules'),
                  'variables': sync_bundled_variables(db, workflows / 'variables')}
    else:
        with TemporaryDirectory() as directory:
            root = Path(directory)
            for name, text in request['files'].items():
                path = root / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(text, encoding='utf-8')
            result = sync_bundled_rules(db, root)
finally:
    db.close()
print(json.dumps(result))
"#;

const PYTHON_MODELS: &str = r#"
import json
import sys

from gobby.utils.strict_yaml import load_strict_yaml
from gobby.workflows.agent_models import AgentDefinitionBody
from gobby.workflows.definitions import RuleDefinitionBody

request = json.load(sys.stdin)
print(json.dumps({
    'rules': {name: RuleDefinitionBody.model_validate(body).model_dump(mode='json')
              for name, body in request['rules'].items()},
    'agents': {key: AgentDefinitionBody.model_validate(load_strict_yaml(text)).model_dump(mode='json')
               for key, text in request['agents'].items()},
}))
"#;

fn python_oracle(code: &str, input: Value) -> Value {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut process = Command::new("uv")
        .args(["run", "--no-sync", "python", "-c", code])
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start the Python conformance oracle");
    serde_json::to_writer(process.stdin.take().expect("oracle stdin"), &input)
        .expect("send the fixture to the oracle");
    let output = process.wait_with_output().expect("wait for the oracle");
    assert!(
        output.status.success(),
        "Python conformance oracle failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("oracle JSON")
}

async fn read_rows(pool: &Pool, sql: &str) -> BTreeMap<String, Value> {
    pool.get()
        .await
        .expect("connect to isolated registry")
        .query(sql, &[])
        .await
        .expect("read published rows")
        .into_iter()
        .map(|row| {
            let body: &str = row.get(1);
            (
                row.get(0),
                serde_json::from_str(body).expect("persisted JSON"),
            )
        })
        .collect()
}

fn assert_same_rows(rust: &BTreeMap<String, Value>, python: &BTreeMap<String, Value>) {
    assert_eq!(
        rust.keys().collect::<Vec<_>>(),
        python.keys().collect::<Vec<_>>()
    );
    for (name, row) in rust {
        assert_eq!(row, &python[name], "published row {name}");
    }
}

#[test]
fn every_bundled_body_parses() {
    let Some(rust_db) = migrated_database() else {
        return;
    };
    let python_db = migrated_database().expect("second isolated database");
    let rust_pool = fixture_pool(rust_db.url());
    let python_pool = fixture_pool(python_db.url());
    let expected = python_oracle(PYTHON_SYNC, json!({"url": python_db.url(), "files": null}));
    assert_eq!(expected["rules"]["errors"], json!([]));
    assert_eq!(expected["variables"]["errors"], json!([]));

    let rules = fixture_runtime().block_on(async {
        let rule_report = sync_embedded_rules(&rust_pool).await;
        let variable_report = sync_embedded_variables(&rust_pool).await;
        assert!(rule_report.errors.is_empty(), "{rule_report:?}");
        assert!(variable_report.errors.is_empty(), "{variable_report:?}");

        let rules = read_rows(&rust_pool, RULE_ROWS).await;
        let variables = read_rows(&rust_pool, VARIABLE_ROWS).await;
        assert!(!rules.is_empty(), "embedded rule corpus is empty");
        assert!(!variables.is_empty(), "embedded variable corpus is empty");
        assert_same_rows(&rules, &read_rows(&python_pool, RULE_ROWS).await);
        assert_same_rows(&variables, &read_rows(&python_pool, VARIABLE_ROWS).await);
        rules
            .into_iter()
            .map(|(name, mut row)| (name, row["definition_json"].take()))
            .collect::<BTreeMap<_, _>>()
    });

    let agents: BTreeMap<_, _> = BUNDLED
        .under("workflows/agents")
        .filter(|(path, _)| path.ends_with(".yaml"))
        .map(|(path, bytes)| {
            (
                path,
                std::str::from_utf8(bytes).expect("agent YAML is UTF-8"),
            )
        })
        .collect();
    let expected = python_oracle(PYTHON_MODELS, json!({"rules": rules, "agents": agents}));
    for (name, body) in &rules {
        let parsed =
            RuleDefinitionBody::parse(body).unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(
            parsed.normalized, expected["rules"][name],
            "normalized rule {name}"
        );
    }
    let mut workflows = 0;
    for (path, text) in agents {
        let agent = check_yaml(text).unwrap_or_else(|error| panic!("{path}: {error:?}"));
        workflows += usize::from(!agent.normalized()["step_workflow"].is_null());
        assert_eq!(
            agent.normalized(),
            &expected["agents"][path],
            "normalized agent {path}"
        );
    }
    assert!(workflows > 0, "embedded step workflows are missing");
    let invalid = check_yaml("name: fixture\nstep_workflow:\n  steps: []\n");
    let Err(FileCheckError::Invalid(issues)) = invalid else {
        panic!("expected a nested validation error, got {invalid:?}");
    };
    assert!(
        issues
            .iter()
            .any(|issue| issue.location == ["step_workflow", "steps"])
    );
}

#[test]
fn normalization_matches_python_sync() {
    let Some(rust_db) = migrated_database() else {
        return;
    };
    let python_db = migrated_database().expect("second isolated database");
    let rust_pool = fixture_pool(rust_db.url());
    let python_pool = fixture_pool(python_db.url());
    let files = BTreeMap::from([
        (
            "nested/overlays.yaml",
            r#"
audience: developer
tags: [file-tag]
sources: [claude]
rules:
  fixture-fallback:
    event: before_tool
    effect: {type: inject_context, template: '{{ rule_digest }} / {{ other }}'}
  fixture-override:
    event: before_tool
    group: row-group
    audience: null
    sources: null
    tags: [row-tag]
    enabled: false
    priority: 7
    description: row metadata
    effect: {type: block, reason: synthetic}
  fixture-scalar: 42
"#
            .to_owned(),
        ),
        ("duplicate.yaml", "rules: {}\nrules: {}\n".to_owned()),
        ("missing-envelope.yaml", "version: '1.0.0'\n".to_owned()),
        (
            "lengths.yaml",
            format!(
                "rules:\n  fixture-at-cap:\n    event: before_tool\n    effect: {{type: block, reason: synthetic, command_pattern: '{}'}}\n  fixture-over-cap:\n    event: before_tool\n    effect: {{type: block, reason: synthetic, command_pattern: '{}'}}\n",
                "é".repeat(2048),
                "é".repeat(2049)
            ),
        ),
    ]);
    let python = python_oracle(PYTHON_SYNC, json!({"url": python_db.url(), "files": files}));
    assert_eq!(python["synced"], 3);
    assert_eq!(python["skipped"], 1);
    let errors = python["errors"].as_array().expect("Python sync errors");
    assert_eq!(errors.len(), 3, "Python fixture diagnostics: {errors:?}");
    assert!(errors.iter().any(|error| {
        error
            .as_str()
            .is_some_and(|text| text.contains("regex length 2049 exceeds configured cap 2048"))
    }));

    let scan: Vec<_> = files
        .iter()
        .map(|(path, text)| RuleFile {
            relative_path: Path::new(path),
            text,
            project_id: None,
        })
        .collect();
    fixture_runtime().block_on(async {
        let rust = sync_bundled_rules(
            &rust_pool,
            RuleScan {
                files: &scan,
                tag: "gobby",
                project_id: None,
                authoritative: true,
            },
        )
        .await;
        assert_eq!(rust.skipped, 1);
        assert!(
            rust.errors
                .iter()
                .any(|error| error.contains("duplicate.yaml") && error.contains("duplicate"))
        );
        assert!(
            rust.errors
                .iter()
                .any(|error| error.contains("fixture-scalar") && error.contains("not a dict"))
        );
        let mut published = read_rows(&rust_pool, RULE_ROWS).await;
        let over_cap = published.remove("fixture-over-cap");
        assert_same_rows(&published, &read_rows(&python_pool, RULE_ROWS).await);
        assert!(
            over_cap.is_none(),
            "over-cap rule reached the native registry: {rust:?}"
        );
        assert_eq!(rust.synced, 3, "{rust:?}");
        assert_eq!(rust.errors.len(), errors.len(), "{rust:?}");
    });
}
