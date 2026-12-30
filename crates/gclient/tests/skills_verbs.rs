//! Skills hub and local skill parity through the public operator entry point.

use crate::config_verb::{assert_exit, text, OperatorProgram};
use crate::mock_daemon::MockDaemon;
use crate::sessions_verbs::cli_golden::CliGolden;
use serde_json::{json, Value};

const TOKEN: &str = "skills-fixture-operator";
const VALUES: &str = "/api/config/values";
const HUBS: &str = "/api/skills/hubs";
const SEARCH: &str = "/api/skills/hubs/search";

async fn replay(program: &OperatorProgram, daemon: &MockDaemon, case: &str, token: Option<&str>) {
    let golden =
        CliGolden::load(&format!("cli_v4_skills_{case}")).expect("recorded skill CLI case");
    assert!(golden.invocation.stdin.is_none());
    let cwd = program.cwd().to_str().expect("UTF-8 temporary directory");
    let arguments: Vec<_> = golden
        .invocation
        .argv
        .iter()
        .map(|arg| arg.replace("@root:cwd@", cwd))
        .collect();
    let args: Vec<_> = arguments.iter().map(String::as_str).collect();
    let output = program.run(daemon.url(), token, &args).await;
    golden.assert_output(
        output.status.code().expect("command exit code"),
        &text(&output.stdout).replace(cwd, "@root:cwd@"),
        text(&output.stderr),
    );
}

#[tokio::test]
async fn help_and_usage_cases_match_recordings_without_daemon_requests() {
    let program = OperatorProgram::new();
    let daemon = MockDaemon::start(TOKEN).await;
    for case in [
        "hub_help",
        "hub_unknown_subcommand",
        "hub_add_unknown_option",
        "hub_list_unknown_option",
        "init_unknown_option",
        "new_unknown_option",
        "search_unknown_option",
        "validate_unknown_option",
    ] {
        replay(&program, &daemon, case, None).await;
    }
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn init_creates_the_project_skills_directory_and_is_repeatable() {
    let program = OperatorProgram::new();
    let daemon = MockDaemon::start(TOKEN).await;
    let skills_dir = program.cwd().join(".gobby/skills");
    assert!(!skills_dir.exists());
    replay(&program, &daemon, "init_initialized", None).await;
    assert!(skills_dir.is_dir());
    let output = program.run(daemon.url(), None, &["skills", "init"]).await;
    assert_exit(&output, 0);
    assert_eq!(
        text(&output.stdout),
        "Skills directory already exists: .gobby/skills/\n\nSkills initialized successfully!\n"
    );
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn new_creates_all_scaffold_paths_and_preserves_existing_content() {
    let program = OperatorProgram::new();
    let daemon = MockDaemon::start(TOKEN).await;
    replay(&program, &daemon, "new_scaffold", None).await;
    let skill_dir = program.cwd().join("synthetic-new-orchard");
    for name in ["scripts", "assets", "references"] {
        assert!(skill_dir.join(name).is_dir(), "missing {name}");
    }
    let skill_file = skill_dir.join("SKILL.md");
    let original = std::fs::read_to_string(&skill_file).expect("read scaffold");
    assert!(original.starts_with(concat!(
        "---\nname: synthetic-new-orchard\n",
        "description: Inspect a synthetic orchard.\nversion: \"1.0.0\"\n"
    )));
    assert!(original.contains("\n# Synthetic New Orchard\n"));
    let output = program
        .run(
            daemon.url(),
            None,
            &["skills", "new", "synthetic-new-orchard"],
        )
        .await;
    assert_exit(&output, 1);
    assert!(text(&output.stderr).contains("Directory already exists: synthetic-new-orchard"));
    assert_eq!(std::fs::read_to_string(&skill_file).unwrap(), original);
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn validate_matches_valid_and_missing_files_without_daemon_requests() {
    let program = OperatorProgram::new();
    let daemon = MockDaemon::start(TOKEN).await;
    let skill_dir = program.cwd().join("fixture-skill");
    std::fs::create_dir(&skill_dir).expect("create skill fixture directory");
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: fixture-skill\ndescription: Inspect fixture skills.\n---\n\n# Fixture\n",
    )
    .expect("write SKILL.md fixture");
    replay(&program, &daemon, "validate_valid", None).await;
    replay(&program, &daemon, "validate_missing_file", None).await;
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn hub_list_reads_the_catalog_and_keeps_display_order() {
    let program = OperatorProgram::new();
    let daemon = MockDaemon::start(TOKEN).await;
    daemon.enqueue(
        "GET",
        HUBS,
        200,
        json!({"hubs": [
            {"name": "anthropic-skills", "type": "github-collection", "base_url": null},
            {"name": "gobby-topic", "type": "github-topic", "base_url": null},
            {"name": "claude-plugins", "type": "claude-plugins", "base_url": "https://claude-plugins.dev"},
            {"name": "clawdhub", "type": "clawdhub", "base_url": null},
            {"name": "skillsmp", "type": "skillsmp", "base_url": "https://skillsmp.com/api/v1"}
        ]}),
    );
    replay(&program, &daemon, "hub_list_configured", Some(TOKEN)).await;
    assert_requests(&daemon, &[("GET", HUBS)]);
}

#[tokio::test]
async fn search_passes_hub_and_limit_and_matches_the_unknown_hub_recording() {
    let program = OperatorProgram::new();
    let daemon = MockDaemon::start(TOKEN).await;
    // Python's CLI prints the empty results message even when hub_errors names the missing hub.
    daemon.enqueue(
        "GET",
        SEARCH,
        200,
        json!({
            "query": "synthetic-orchard",
            "results": [],
            "count": 0,
            "hub_errors": {"synthetic-missing": "Unknown hub: synthetic-missing"}
        }),
    );
    replay(&program, &daemon, "search_unknown_hub", Some(TOKEN)).await;
    let requests = daemon.requests();
    let [request] = requests.as_slice() else {
        panic!("expected one skill hub search: {requests:?}");
    };
    assert_eq!(request.method, "GET");
    assert_eq!(
        request.authorization.as_deref(),
        Some("Bearer skills-fixture-operator")
    );
    let url = reqwest::Url::parse(&format!("http://localhost{}", request.target)).unwrap();
    assert_eq!(url.path(), SEARCH);
    let query: std::collections::BTreeMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(
        query,
        [
            ("hub_name".into(), "synthetic-missing".into()),
            ("limit".into(), "20".into()),
            ("q".into(), "synthetic-orchard".into()),
        ]
        .into()
    );
}

fn assert_requests(daemon: &MockDaemon, expected: &[(&str, &str)]) {
    let requests = daemon.requests();
    assert_eq!(requests.len(), expected.len());
    for (request, (method, route)) in requests.iter().zip(expected) {
        assert_eq!(request.method, *method);
        assert_eq!(request.target, *route);
        assert_eq!(
            request.authorization.as_deref(),
            Some("Bearer skills-fixture-operator")
        );
    }
}

fn config_snapshot(daemon: &MockDaemon, revision: u64, hubs: Value) {
    daemon.enqueue(
        "GET",
        VALUES,
        200,
        json!({"revision": revision, "desired": {"skills": {"hubs": hubs}}}),
    );
}

#[tokio::test]
async fn hub_add_writes_the_recorded_key_with_one_compare_and_set() {
    let program = OperatorProgram::new();
    let daemon = MockDaemon::start(TOKEN).await;
    let key = "skills.hubs.synthetic-fixture-hub.type";
    config_snapshot(&daemon, 7, json!({}));
    daemon.enqueue(
        "PATCH",
        VALUES,
        200,
        json!({
            "committed": true, "revision": 8, "changed_keys": [key],
            "apply_status": "pending_restart", "pending_restart_keys": [key],
            "failed_live_keys": {}
        }),
    );
    replay(&program, &daemon, "hub_add_added", Some(TOKEN)).await;
    assert_requests(&daemon, &[("GET", VALUES), ("PATCH", VALUES)]);
    assert_eq!(
        daemon.requests()[1].body,
        Some(json!({"expected_revision": 7, "values": {(key): "clawdhub"}}))
    );
}

#[tokio::test]
async fn hub_add_rechecks_the_name_after_a_conflict_and_does_not_overwrite_the_winner() {
    let program = OperatorProgram::new();
    let daemon = MockDaemon::start(TOKEN).await;
    config_snapshot(&daemon, 7, json!({}));
    daemon.enqueue(
        "PATCH",
        VALUES,
        409,
        json!({"error": {
            "code": "revision_conflict", "message": "Configuration revision is stale",
            "path": ["expected_revision"], "retryable": true
        }}),
    );
    config_snapshot(&daemon, 8, json!({"orchard": {"type": "claude-plugins"}}));
    let output = program
        .run(
            daemon.url(),
            Some(TOKEN),
            &["skills", "hub", "add", "orchard", "--type", "clawdhub"],
        )
        .await;
    assert_exit(&output, 1);
    assert!(output.stdout.is_empty());
    assert_eq!(
        text(&output.stderr),
        "Error: Hub 'orchard' already exists. Choose another name, or update skills.hubs.orchard through configuration.\n"
    );
    assert_requests(
        &daemon,
        &[("GET", VALUES), ("PATCH", VALUES), ("GET", VALUES)],
    );
}

#[tokio::test]
async fn hub_add_stores_only_the_auth_reference_and_does_not_echo_credentials_in_errors() {
    let program = OperatorProgram::new();
    let daemon = MockDaemon::start(TOKEN).await;
    const AUTH_REFERENCE: &str = "SYNTHETIC_ORCHARD_API_KEY";
    const REFLECTED_SECRET: &str = "synthetic-hub-credential-value";
    config_snapshot(&daemon, 7, json!({}));
    daemon.enqueue(
        "PATCH",
        VALUES,
        422,
        json!({"error": {
            "code": "validation_error", "message": format!("invalid hub: {TOKEN} {REFLECTED_SECRET}"),
            "path": ["values", "skills.hubs.orchard.auth_key_name"], "retryable": false
        }}),
    );
    let output = program
        .run(
            daemon.url(),
            Some(TOKEN),
            &[
                "skills",
                "hub",
                "add",
                "orchard",
                "--type",
                "skillsmp",
                "--url",
                "https://example.test/api",
                "--auth-key",
                AUTH_REFERENCE,
            ],
        )
        .await;
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let error = text(&output.stderr);
    assert!(error.starts_with("Error:"));
    assert!(!error.contains(TOKEN));
    assert!(!error.contains(REFLECTED_SECRET));
    assert_requests(&daemon, &[("GET", VALUES), ("PATCH", VALUES)]);
    assert_eq!(
        daemon.requests()[1].body,
        Some(json!({"expected_revision": 7, "values": {
            "skills.hubs.orchard.type": "skillsmp",
            "skills.hubs.orchard.base_url": "https://example.test/api",
            "skills.hubs.orchard.auth_key_name": AUTH_REFERENCE
        }}))
    );
}
