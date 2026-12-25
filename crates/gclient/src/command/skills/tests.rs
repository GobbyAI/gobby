use serde_json::{json, Value};

use super::run;
use crate::command::operator::{cli_golden::CliGolden, OperatorClient, OperatorOutput};
use crate::mock_daemon::MockDaemon;

mod mutate;

const LIST: &str = "/api/skills";

async fn replay(case: &str, response: Option<Value>) -> (CliGolden, OperatorOutput, MockDaemon) {
    let golden = CliGolden::load(case).expect("recorded skills case");
    let (group, args) = golden.invocation.argv.split_first().expect("skills group");
    assert_eq!(group, "skills");
    assert!(golden.invocation.stdin.is_none());
    let daemon = MockDaemon::start("operator").await;
    if let Some(response) = response {
        daemon.enqueue("GET", LIST, 200, response);
    }
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let output = run(args, &client).await;
    (golden, output, daemon)
}

#[tokio::test]
async fn skills_group_help_matches_recording_without_requests() {
    let (golden, output, daemon) = replay("cli_v4_skills_help", None).await;
    assert!(daemon.requests().is_empty());
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
}

#[tokio::test]
async fn skills_unknown_command_matches_recording_without_requests() {
    let (golden, output, daemon) = replay("cli_v4_skills_unknown_subcommand", None).await;
    assert!(daemon.requests().is_empty());
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
}

#[tokio::test]
async fn skills_list_unknown_option_matches_recording_without_requests() {
    let (golden, output, daemon) = replay("cli_v4_skills_list_unknown_option", None).await;
    assert!(daemon.requests().is_empty());
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
}

#[tokio::test]
async fn skills_list_matches_recording_with_category_filter() {
    let response = json!({"skills": [{
        "name": "synthetic-orchard",
        "description": "Inspect a synthetic orchard.",
        "enabled": true,
        "metadata": {"category": "fixture"},
        "project_id": null
    }]});
    let (golden, output, daemon) = replay("cli_v4_skills_list_seeded", Some(response)).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].target, "/api/skills?category=fixture&limit=50");
    assert_eq!(requests[0].body, None);
}

#[tokio::test]
async fn skills_list_filters_nested_tags_before_limit_and_projects_json() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "GET",
        LIST,
        200,
        json!({"skills": [
            {"name": "a", "description": "No match", "enabled": false, "metadata": {"tags": ["cli"]}},
            {"name": "b", "description": "Café", "enabled": false, "version": "1.2.3",
             "metadata": {"skillport": {"category": "ops & tools", "tags": ["cli", "shell"]}}},
            {"name": "c", "description": "Another match", "enabled": false,
             "metadata": {"skillport": {"tags": ["data"]}}}
        ]}),
    );
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let args = [
        "list",
        "-c",
        "ops & tools",
        "-t",
        "data, cli",
        "--disabled",
        "-n1",
        "--json",
    ]
    .map(str::to_owned);
    let output = run(&args, &client).await;
    assert_eq!(
        output,
        OperatorOutput {
            stdout: concat!(
                "[\n  {\n    \"name\": \"b\",\n    \"description\": \"Caf\\u00e9\",\n",
                "    \"enabled\": false,\n    \"version\": \"1.2.3\",\n",
                "    \"category\": \"ops & tools\",\n    \"tags\": [\n      \"cli\",\n",
                "      \"shell\"\n    ]\n  }\n]\n",
            )
            .into(),
            ..OperatorOutput::default()
        },
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].target,
        "/api/skills?category=ops+%26+tools&enabled=false&limit=10000"
    );
}

#[tokio::test]
async fn skills_list_truncates_description_by_character_and_escapes_terminal_fields() {
    let daemon = MockDaemon::start("operator").await;
    let prefix = "é".repeat(59);
    daemon.enqueue(
        "GET",
        LIST,
        200,
        json!({"skills": [{"name": "synthetic\u{1b}[31m", "enabled": false,
            "description": format!("{prefix}\nend"),
            "metadata": {"skillport": {"category": "ops\u{202e}"}}
        }]}),
    );
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let output = run(&["list".into()], &client).await;
    assert_eq!(
        output,
        OperatorOutput {
            stdout: format!("✗ synthetic\\u{{1b}}[31m [ops\\u{{202e}}] - {prefix}\\n\n"),
            ..OperatorOutput::default()
        },
    );
}

const SHOW_HELP: &str = concat!(
    "Usage: gobby skills show [OPTIONS] NAME\n",
    "\n  Show details of a specific skill.\n\nOptions:\n",
    "  --json  Output as JSON\n",
    "  --help  Show this message and exit.\n",
);

const DOC_HELP: &str = concat!(
    "Usage: gobby skills doc [OPTIONS]\n",
    "\n  Generate documentation for installed skills.\n\n",
    "  Creates a markdown table or JSON list of all installed skills. Use --output\n",
    "  to write to a file instead of stdout.\n\nOptions:\n",
    "  -o, --output TEXT         Output file path\n",
    "  --format [markdown|json]  Output format\n",
    "  --help                    Show this message and exit.\n",
);

async fn run_with(args: &[&str], response: Option<Value>) -> (OperatorOutput, MockDaemon) {
    let daemon = MockDaemon::start("operator").await;
    if let Some(response) = response {
        daemon.enqueue("GET", LIST, 200, response);
    }
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    let output = run(&args, &client).await;
    (output, daemon)
}

/// The target of the one bodiless GET the daemon received.
fn only_get(daemon: &MockDaemon) -> String {
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].body, None);
    requests[0].target.clone()
}

fn usage(stderr: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 2,
        stderr: stderr.into(),
        ..OperatorOutput::default()
    }
}

fn printed(stdout: &str) -> OperatorOutput {
    OperatorOutput {
        stdout: stdout.into(),
        ..OperatorOutput::default()
    }
}

#[tokio::test]
async fn skills_show_unknown_option_matches_recording_without_requests() {
    let (golden, output, daemon) = replay("cli_v4_skills_show_unknown_option", None).await;
    assert!(daemon.requests().is_empty());
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
}

#[tokio::test]
async fn skills_show_matches_recording_with_global_row() {
    let response = json!({"skills": [{
        "id": "b4440000-0000-4000-8000-000000000003",
        "name": "synthetic-orchard",
        "description": "Inspect a synthetic orchard.",
        "content": "Check the fixture trees.",
        "version": "1.0.0",
        "license": null,
        "enabled": true,
        "metadata": {"category": "fixture", "tags": ["synthetic-orchard"]},
        "source_type": "local",
        "source_path": null,
        "compatibility": null,
        "project_id": null
    }]});
    let (golden, output, daemon) = replay("cli_v4_skills_show_seeded", Some(response)).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert_eq!(only_get(&daemon), "/api/skills?limit=-1");
}

#[tokio::test]
async fn skills_show_and_doc_help_and_usage_errors_send_no_requests() {
    let cases: [(&[&str], OperatorOutput); 7] = [
        (&["show", "--help"], printed(SHOW_HELP)),
        (&["doc", "--help"], printed(DOC_HELP)),
        (
            &["show"],
            usage(concat!(
                "Usage: gobby skills show [OPTIONS] NAME\n",
                "Try 'gobby skills show --help' for help.\n\n",
                "Error: Missing argument 'NAME'.\n",
            )),
        ),
        (
            &["show", "a", "b"],
            usage(concat!(
                "Usage: gobby skills show [OPTIONS] NAME\n",
                "Try 'gobby skills show --help' for help.\n\n",
                "Error: Got unexpected extra argument (b)\n",
            )),
        ),
        (
            &["show", "--json=1", "a"],
            usage("Error: Option '--json' does not take a value.\n"),
        ),
        (
            &["doc", "--format", "xml"],
            usage(concat!(
                "Usage: gobby skills doc [OPTIONS]\n",
                "Try 'gobby skills doc --help' for help.\n\n",
                "Error: Invalid value for '--format': 'xml' is not one of 'markdown', 'json'.\n",
            )),
        ),
        (
            &["doc", "-o"],
            usage("Error: Option '-o' requires an argument.\n"),
        ),
    ];
    for (args, expected) in cases {
        let (output, daemon) = run_with(args, None).await;
        assert_eq!(output, expected, "{args:?}");
        assert!(daemon.requests().is_empty(), "{args:?}");
    }
}

#[tokio::test]
async fn skills_show_prefers_the_global_row_and_escapes_text_output() {
    let response = json!({"skills": [
        {"name": "syn", "description": "Project copy", "content": "project", "enabled": true,
         "project_id": "7ae5f185-09c6-53a6-9db6-cb06ff5bb2b7"},
        {"name": "syn", "description": null, "content": "line one\n\u{1b}[2J line two",
         "version": null, "license": "MIT", "enabled": false, "source_type": "filesystem",
         "source_path": "/synthetic/SKILL.md", "project_id": null},
        {"name": "syn-other", "description": "Other", "content": "other", "enabled": true,
         "project_id": null}
    ]});
    let (output, daemon) = run_with(&["show", "syn"], Some(response)).await;
    assert_eq!(
        output,
        printed(concat!(
            "Name: syn\nDescription: None\nLicense: MIT\nEnabled: False\n",
            "Source: filesystem\nPath: /synthetic/SKILL.md\n\nContent:\n",
            "----------------------------------------\n",
            "line one\n\\u{1b}[2J line two\n",
        )),
    );
    assert_eq!(only_get(&daemon), "/api/skills?limit=-1");
}

#[tokio::test]
async fn skills_show_json_projects_python_fields_with_ascii_escapes() {
    let response = json!({"skills": [{
        "name": "syn", "description": "Café", "content": "line one\nline two",
        "version": null, "license": "MIT", "enabled": false, "source_type": "filesystem",
        "source_path": "/synthetic/SKILL.md", "compatibility": "synthetic-runtime",
        "metadata": {"category": "top", "skillport": {"category": "ops", "tags": ["cli"]}},
        "project_id": null
    }]});
    let (output, _daemon) = run_with(&["show", "syn", "--json"], Some(response)).await;
    assert_eq!(
        output,
        printed(concat!(
            "{\n  \"name\": \"syn\",\n  \"description\": \"Caf\\u00e9\",\n",
            "  \"version\": null,\n  \"license\": \"MIT\",\n  \"enabled\": false,\n",
            "  \"source_type\": \"filesystem\",\n",
            "  \"source_path\": \"/synthetic/SKILL.md\",\n",
            "  \"compatibility\": \"synthetic-runtime\",\n",
            "  \"content\": \"line one\\nline two\",\n  \"category\": \"ops\",\n",
            "  \"tags\": [\n    \"cli\"\n  ]\n}\n",
        )),
    );
}

#[tokio::test]
async fn skills_show_not_found_ignores_project_rows_and_exits_one() {
    let project_only = json!({"skills": [{
        "name": "café", "description": "Project copy", "content": "x", "enabled": true,
        "project_id": "7ae5f185-09c6-53a6-9db6-cb06ff5bb2b7"
    }]});
    let (output, _daemon) = run_with(&["show", "café"], Some(project_only.clone())).await;
    assert_eq!(
        output,
        OperatorOutput {
            exit: 1,
            stdout: "Skill not found: café\n".into(),
            ..OperatorOutput::default()
        },
    );
    let (output, _daemon) = run_with(&["show", "--json", "café"], Some(project_only)).await;
    assert_eq!(
        output,
        OperatorOutput {
            exit: 1,
            stdout: "{\"error\": \"Skill not found\", \"name\": \"caf\\u00e9\"}\n".into(),
            ..OperatorOutput::default()
        },
    );
}

#[tokio::test]
async fn skills_doc_unknown_option_matches_recording_without_requests() {
    let (golden, output, daemon) = replay("cli_v4_skills_doc_unknown_option", None).await;
    assert!(daemon.requests().is_empty());
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
}

#[tokio::test]
async fn skills_doc_matches_markdown_recording() {
    let response = json!({"skills": [{
        "name": "synthetic-orchard",
        "description": "Inspect a synthetic orchard.",
        "enabled": true,
        "version": "1.0.0",
        "metadata": {"category": "fixture", "tags": ["synthetic-orchard"]},
        "project_id": null
    }]});
    let (golden, output, daemon) = replay("cli_v4_skills_doc_markdown", Some(response)).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert_eq!(only_get(&daemon), "/api/skills?limit=50");
}

fn doc_rows() -> Value {
    let long = format!("{}|tail", "é".repeat(48));
    json!({"skills": [
        {"name": "a|b", "description": long, "enabled": false, "version": "2.0.0",
         "metadata": {"skillport": {"category": "ops|tools", "tags": ["cli"]}}},
        {"name": "syn\u{1b}", "description": null, "enabled": true,
         "metadata": {"skillport": {"category": ""}}}
    ]})
}

#[tokio::test]
async fn skills_doc_markdown_cuts_descriptions_escapes_pipes_and_terminal_controls() {
    let (output, daemon) = run_with(&["doc"], Some(doc_rows())).await;
    let cut = format!("{}\\|t...", "é".repeat(48));
    assert_eq!(
        output,
        printed(&format!(
            concat!(
                "# Installed Skills\n\n| Name | Description | Category | Enabled |\n",
                "|------|-------------|----------|---------|\n",
                "| a\\|b | {cut} | ops\\|tools | ✗ |\n",
                "| syn\\u{{1b}} |  | - | ✓ |\n",
            ),
            cut = cut,
        )),
    );
    assert_eq!(only_get(&daemon), "/api/skills?limit=50");
}

#[tokio::test]
async fn skills_doc_json_format_matches_python_list_projection() {
    let (output, _daemon) = run_with(&["doc", "--format=json"], Some(doc_rows())).await;
    let description = format!("{}|tail", "\\u00e9".repeat(48));
    assert_eq!(
        output,
        printed(&format!(
            concat!(
                "[\n  {{\n    \"name\": \"a|b\",\n    \"description\": \"{description}\",\n",
                "    \"enabled\": false,\n    \"version\": \"2.0.0\",\n",
                "    \"category\": \"ops|tools\",\n    \"tags\": [\n      \"cli\"\n    ]\n  }},\n",
                "  {{\n    \"name\": \"syn\\u001b\",\n    \"description\": null,\n",
                "    \"enabled\": true,\n    \"version\": null,\n    \"category\": \"\",\n",
                "    \"tags\": []\n  }}\n]\n",
            ),
            description = description,
        )),
    );
}

#[tokio::test]
async fn skills_doc_without_skills_prints_python_message_and_writes_nothing() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("skills.md");
    let path_text = path.to_str().expect("utf-8 path");
    let (output, _daemon) = run_with(&["doc", "-o", path_text], Some(json!({"skills": []}))).await;
    assert_eq!(output, printed("No skills installed.\n"));
    assert!(!path.exists());
}

#[tokio::test]
async fn skills_doc_output_writes_raw_content_without_trailing_newline() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("skills.json");
    let path_text = path.to_str().expect("utf-8 path");
    let (output, _daemon) = run_with(
        &["doc", "--output", path_text, "--format", "json"],
        Some(doc_rows()),
    )
    .await;
    assert_eq!(output, printed(&format!("Written to {path_text}\n")));
    let written = std::fs::read_to_string(&path).expect("written documentation");
    assert!(written.starts_with("[\n  {\n    \"name\": \"a|b\""));
    assert!(written.contains("\"name\": \"syn\\u001b\""));
    assert!(written.ends_with("\"tags\": []\n  }\n]"));

    let path = directory.path().join("skills.md");
    let path_text = path.to_str().expect("utf-8 path");
    let inline = format!("-o{path_text}");
    let (output, _daemon) = run_with(&["doc", &inline], Some(doc_rows())).await;
    assert_eq!(output, printed(&format!("Written to {path_text}\n")));
    let written = std::fs::read_to_string(&path).expect("written documentation");
    assert!(written.starts_with("# Installed Skills\n"));
    assert!(written.ends_with("| syn\u{1b} |  | - | ✓ |"));
}

#[tokio::test]
async fn skills_doc_output_failure_reports_python_os_error() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("missing").join("skills.md");
    let path_text = path.to_str().expect("utf-8 path");
    let (output, _daemon) = run_with(&["doc", "-o", path_text], Some(doc_rows())).await;
    assert_eq!(
        output,
        OperatorOutput {
            exit: 1,
            stderr: format!(
                "Error: Failed to write documentation to {path_text}: \
                 [Errno 2] No such file or directory: '{path_text}'\n"
            ),
            ..OperatorOutput::default()
        },
    );
}

#[tokio::test]
async fn skills_doc_output_uses_python_normalized_path_and_repr() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let base = directory.path().to_str().expect("utf-8 path");

    // Python writes through `Path(output)`: empty and `.` parts and a trailing slash drop.
    let raw = format!("{base}//./skills.md/");
    let (output, _daemon) = run_with(&["doc", "-o", &raw], Some(doc_rows())).await;
    assert_eq!(output, printed(&format!("Written to {raw}\n")));
    let written = std::fs::read_to_string(directory.path().join("skills.md"))
        .expect("documentation at the normalized path");
    assert!(written.starts_with("# Installed Skills\n"));

    // The OSError names the normalized path in full `repr` escaping, printable text kept.
    let raw =
        format!("{base}//missing/./it's é\t\u{1}\u{7f}\u{85}\u{a0}\u{200b}\u{e000}\u{f0000}.md");
    let (output, _daemon) = run_with(&["doc", "-o", &raw], Some(doc_rows())).await;
    assert_eq!(output.exit, 1);
    assert!(output.stdout.is_empty());
    let tail = format!(
        ": [Errno 2] No such file or directory: \
         \"{base}/missing/it's é\\t\\x01\\x7f\\x85\\xa0\\u200b\\ue000\\U000f0000.md\"\n"
    );
    assert!(
        output.stderr.ends_with(&tail),
        "stderr {:?} should end with {tail:?}",
        output.stderr
    );
}
