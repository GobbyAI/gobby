//! `skills enable`, `disable` and `meta get/set/unset`: Python's local writes, through the
//! daemon's skill list and its `PUT /api/skills/{id}`.

use std::path::Path;

use serde_json::{json, Value};

use super::super::run;
use crate::command::operator::{cli_golden::CliGolden, OperatorClient, OperatorOutput};
use crate::mock_daemon::MockDaemon;

const LIST: &str = "/api/skills";
const LOOKUP: &str = "/api/skills?limit=-1";
const ORCHARD: &str = "synthetic-orchard";
const ROW_ID: &str = "b4440000-0000-4000-8000-000000000003";
const ROW: &str = "/api/skills/b4440000-0000-4000-8000-000000000003";
const NOT_FINITE: &str = "Error updating skill metadata: value is not finite JSON\n";
const SURROGATE: &str = "Error updating skill metadata: value has an unpaired surrogate\n";
const OUT_OF_RANGE: &str = "Error updating skill metadata: integer is out of range\n";

/// The list the lookup reads: a project row of the same name ahead of the global row, so
/// only the global row (Python's `get_by_name` without a project) may be chosen.
fn listing(enabled: bool, metadata: Value) -> Value {
    json!({"skills": [
        {"id": "b4440000-0000-4000-8000-0000000000ff", "name": ORCHARD,
         "description": "A project copy.", "enabled": !enabled,
         "metadata": {"category": "project"},
         "project_id": "c0ffee00-0000-4000-8000-000000000001"},
        {"id": ROW_ID, "name": ORCHARD, "description": "Inspect a synthetic orchard.",
         "content": "Check the fixture trees.", "version": "1.0.0", "enabled": enabled,
         "metadata": metadata, "project_id": null}
    ]})
}

/// The seeded row's metadata in `jsonb` key order (shorter keys first).
fn seeded_metadata() -> Value {
    json!({"tags": [ORCHARD], "category": "fixture"})
}

/// Run `args` against a daemon that answers the lookup with `rows` and, when given, the
/// row's `PUT` with `reply`.
async fn mutate(
    args: &[&str],
    rows: Option<Value>,
    reply: Option<(u16, Value)>,
) -> (OperatorOutput, MockDaemon) {
    let daemon = MockDaemon::start("operator").await;
    if let Some(rows) = rows {
        daemon.enqueue("GET", LIST, 200, rows);
    }
    if let Some((status, body)) = reply {
        daemon.enqueue("PUT", ROW, status, body);
    }
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    let output = run(&args, &client).await;
    (output, daemon)
}

fn updated() -> Option<(u16, Value)> {
    Some((
        200,
        json!({"description": "Inspect a synthetic orchard.", "metadata": null}),
    ))
}

/// The daemon saw the global lookup and then, when `body` is given, exactly one `PUT` of
/// the global row carrying `body` byte for byte (key order included).
#[track_caller]
fn assert_requests(daemon: &MockDaemon, body: Option<&Value>) {
    let requests = daemon.requests();
    let expected = if body.is_some() { 2 } else { 1 };
    assert_eq!(
        requests.len(),
        expected,
        "the lookup, then one write if any"
    );
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].target, LOOKUP);
    assert_eq!(requests[0].body, None);
    if let Some(body) = body {
        assert_eq!(requests[1].method, "PUT");
        assert_eq!(requests[1].target, ROW);
        let sent = requests[1].body.as_ref().expect("PUT body");
        assert_eq!(sent, body);
        assert_eq!(
            serde_json::to_string(sent).expect("sent body"),
            serde_json::to_string(body).expect("expected body"),
            "key order"
        );
    }
}

fn printed(stdout: &str) -> OperatorOutput {
    OperatorOutput {
        stdout: stdout.into(),
        ..OperatorOutput::default()
    }
}

fn failed(stdout: &str, stderr: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stdout: stdout.into(),
        stderr: stderr.into(),
    }
}

fn usage(stderr: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 2,
        stderr: stderr.into(),
        ..OperatorOutput::default()
    }
}

/// The one changed column a seeded recording's `db_delta` holds: before and after.
fn recorded_change(case: &str) -> (Value, Value) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/contracts/v3")
        .join(format!("{case}.json"));
    let recording: Value =
        serde_json::from_slice(&std::fs::read(&path).expect("recording")).expect("recording json");
    let changed = &recording["db_delta"][0]["recorded"]["changed"];
    assert_eq!(changed.as_array().map(Vec::len), Some(1), "one change");
    assert_eq!(changed[0]["key"]["name"], ORCHARD);
    (changed[0]["before"].clone(), changed[0]["after"].clone())
}

async fn replay(
    case: &str,
    rows: Option<Value>,
    reply: Option<(u16, Value)>,
) -> (CliGolden, OperatorOutput, MockDaemon) {
    let golden = CliGolden::load(case).expect("recorded skills case");
    let (group, args) = golden.invocation.argv.split_first().expect("skills group");
    assert_eq!(group, "skills");
    assert!(golden.invocation.stdin.is_none());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (output, daemon) = mutate(&args, rows, reply).await;
    (golden, output, daemon)
}

// Recordings.

#[tokio::test]
async fn skills_mutation_recordings_without_requests_replay() {
    for case in [
        "cli_v4_skills_meta_help",
        "cli_v4_skills_meta_unknown_subcommand",
        "cli_v4_skills_enable_unknown_option",
        "cli_v4_skills_disable_unknown_option",
        "cli_v4_skills_meta_get_unknown_option",
        "cli_v4_skills_meta_set_unknown_option",
        "cli_v4_skills_meta_unset_unknown_option",
    ] {
        let (golden, output, daemon) = replay(case, None, None).await;
        assert!(daemon.requests().is_empty(), "{case}");
        golden.assert_output(output.exit, &output.stdout, &output.stderr);
    }
}

#[tokio::test]
async fn skills_enable_replays_recording_with_one_put() {
    let case = "cli_v4_skills_enable_seeded";
    let (before, after) = recorded_change(case);
    let rows = listing(before.as_bool().expect("enabled before"), seeded_metadata());
    let (golden, output, daemon) = replay(case, Some(rows), updated()).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert_eq!(daemon.requests().len(), 2, "lookup then one write");
    assert_requests(&daemon, Some(&json!({"enabled": after})));
}

#[tokio::test]
async fn skills_disable_replays_recording_with_one_put() {
    let case = "cli_v4_skills_disable_seeded";
    let (before, after) = recorded_change(case);
    let rows = listing(before.as_bool().expect("enabled before"), seeded_metadata());
    let (golden, output, daemon) = replay(case, Some(rows), updated()).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert_eq!(daemon.requests().len(), 2, "lookup then one write");
    assert_requests(&daemon, Some(&json!({"enabled": after})));
}

#[tokio::test]
async fn skills_meta_get_replays_recording_without_write() {
    let rows = listing(true, seeded_metadata());
    let (golden, output, daemon) = replay("cli_v4_skills_meta_get_seeded", Some(rows), None).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert_eq!(daemon.requests().len(), 1, "lookup only");
    assert_requests(&daemon, None);
}

#[tokio::test]
async fn skills_meta_set_replays_recording_with_whole_metadata_put() {
    let case = "cli_v4_skills_meta_set_seeded";
    let (before, after) = recorded_change(case);
    let (golden, output, daemon) = replay(case, Some(listing(true, before)), updated()).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert_eq!(daemon.requests().len(), 2, "lookup then one write");
    assert_requests(&daemon, Some(&json!({"metadata": after})));
}

#[tokio::test]
async fn skills_meta_unset_replays_recording_with_whole_metadata_put() {
    let case = "cli_v4_skills_meta_unset_seeded";
    let (before, after) = recorded_change(case);
    let (golden, output, daemon) = replay(case, Some(listing(true, before)), updated()).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert_eq!(daemon.requests().len(), 2, "lookup then one write");
    assert_requests(&daemon, Some(&json!({"metadata": after})));
}

// Help and usage.

#[tokio::test]
async fn skills_mutation_help_and_usage_errors_send_no_request() {
    let enable_usage = "Usage: gobby skills enable [OPTIONS] NAME\n\
        Try 'gobby skills enable --help' for help.\n\n";
    let disable_usage = "Usage: gobby skills disable [OPTIONS] NAME\n\
        Try 'gobby skills disable --help' for help.\n\n";
    let get_usage = "Usage: gobby skills meta get [OPTIONS] NAME KEY\n\
        Try 'gobby skills meta get --help' for help.\n\n";
    let set_usage = "Usage: gobby skills meta set [OPTIONS] NAME KEY VALUE\n\
        Try 'gobby skills meta set --help' for help.\n\n";
    let unset_usage = "Usage: gobby skills meta unset [OPTIONS] NAME KEY\n\
        Try 'gobby skills meta unset --help' for help.\n\n";
    let meta_help = concat!(
        "Usage: gobby skills meta [OPTIONS] COMMAND [ARGS]...\n",
        "\n  Manage skill metadata fields.\n\nOptions:\n",
        "  --help  Show this message and exit.\n\nCommands:\n",
        "  get    Get a metadata field value.\n",
        "  set    Set a metadata field value.\n",
        "  unset  Remove a metadata field.\n",
    );
    let cases = [
        (
            vec!["enable", "--help"],
            printed(concat!(
                "Usage: gobby skills enable [OPTIONS] NAME\n\n  Enable a skill.\n\n",
                "  NAME is the skill name to enable.\n\nOptions:\n",
                "  --help  Show this message and exit.\n",
            )),
        ),
        (
            vec!["disable", "--help"],
            printed(concat!(
                "Usage: gobby skills disable [OPTIONS] NAME\n\n  Disable a skill.\n\n",
                "  NAME is the skill name to disable.\n\nOptions:\n",
                "  --help  Show this message and exit.\n",
            )),
        ),
        (
            vec!["meta", "get", "--help"],
            printed(concat!(
                "Usage: gobby skills meta get [OPTIONS] NAME KEY\n\n",
                "  Get a metadata field value.\n\n",
                "  NAME is the skill name. KEY is the metadata field (supports dot notation for\n",
                "  nested keys).\n\n",
                "  Examples:     gobby skills meta get my-skill author     gobby skills meta get\n",
                "  my-skill skillport.category\n\nOptions:\n",
                "  --help  Show this message and exit.\n",
            )),
        ),
        (
            vec!["meta", "set", "--help"],
            printed(concat!(
                "Usage: gobby skills meta set [OPTIONS] NAME KEY VALUE\n\n",
                "  Set a metadata field value.\n\n",
                "  NAME is the skill name. KEY is the metadata field (supports dot notation for\n",
                "  nested keys). VALUE is the value to set.\n\n",
                "  Examples:     gobby skills meta set my-skill author \"John Doe\"     gobby\n",
                "  skills meta set my-skill skillport.category git\n\nOptions:\n",
                "  --help  Show this message and exit.\n",
            )),
        ),
        (
            vec!["meta", "unset", "--help"],
            printed(concat!(
                "Usage: gobby skills meta unset [OPTIONS] NAME KEY\n\n",
                "  Remove a metadata field.\n\n",
                "  NAME is the skill name. KEY is the metadata field (supports dot notation for\n",
                "  nested keys).\n\n",
                "  Examples:     gobby skills meta unset my-skill author     gobby skills meta\n",
                "  unset my-skill skillport.tags\n\nOptions:\n",
                "  --help  Show this message and exit.\n",
            )),
        ),
        (vec!["meta"], usage(meta_help)),
        (
            vec!["meta", "--bogus"],
            usage(concat!(
                "Usage: gobby skills meta [OPTIONS] COMMAND [ARGS]...\n",
                "Try 'gobby skills meta --help' for help.\n\n",
                "Error: No such option '--bogus'.\n",
            )),
        ),
        (
            vec!["enable"],
            usage(&format!("{enable_usage}Error: Missing argument 'NAME'.\n")),
        ),
        (
            vec!["disable"],
            usage(&format!("{disable_usage}Error: Missing argument 'NAME'.\n")),
        ),
        (
            vec!["enable", "a", "b"],
            usage(&format!(
                "{enable_usage}Error: Got unexpected extra argument (b)\n"
            )),
        ),
        (
            vec!["enable", "--help", "--bogus"],
            usage(&format!("{enable_usage}Error: No such option '--bogus'.\n")),
        ),
        (
            vec!["meta", "get", "x"],
            usage(&format!("{get_usage}Error: Missing argument 'KEY'.\n")),
        ),
        (
            vec!["meta", "get", "x", "k", "extra"],
            usage(&format!(
                "{get_usage}Error: Got unexpected extra argument (extra)\n"
            )),
        ),
        (
            vec!["meta", "set", "x", "k"],
            usage(&format!("{set_usage}Error: Missing argument 'VALUE'.\n")),
        ),
        (
            vec!["meta", "set", "x", "k", "-1"],
            usage(&format!("{set_usage}Error: No such option '-1'.\n")),
        ),
        (
            vec!["meta", "set", "x", "k", "-Infinity"],
            usage(&format!("{set_usage}Error: No such option '-I'.\n")),
        ),
        (
            vec!["meta", "unset", "x", "k", "e1", "e2"],
            usage(&format!(
                "{unset_usage}Error: Got unexpected extra arguments (e1 e2)\n"
            )),
        ),
        (
            vec!["meta", "get", "--help=1"],
            usage("Error: Option '--help' does not take a value.\n"),
        ),
    ];
    for (args, expected) in cases {
        let (output, daemon) = mutate(&args, None, None).await;
        assert_eq!(output, expected, "{args:?}");
        assert!(daemon.requests().is_empty(), "{args:?}");
    }
}

// Lookup.

#[tokio::test]
async fn skills_mutations_report_missing_global_row_on_stderr() {
    // Only a project row carries the name: Python's global lookup finds nothing.
    let project_only = json!({"skills": [{
        "id": "b4440000-0000-4000-8000-0000000000ff", "name": "ghost\u{1b}[2J",
        "enabled": true, "metadata": {"category": "x"},
        "project_id": "c0ffee00-0000-4000-8000-000000000001"
    }]});
    let name = "ghost\u{1b}[2J";
    for args in [
        vec!["enable", name],
        vec!["disable", name],
        vec!["meta", "get", name, "category"],
        vec!["meta", "set", name, "category", "x"],
        vec!["meta", "unset", name, "category"],
    ] {
        let (output, daemon) = mutate(&args, Some(project_only.clone()), None).await;
        assert_eq!(
            output,
            failed("", "Skill not found: ghost\\u{1b}[2J\n"),
            "{args:?}"
        );
        assert_requests(&daemon, None);
    }
}

#[tokio::test]
async fn skills_enable_writes_even_when_already_enabled() {
    let rows = listing(true, seeded_metadata());
    let (output, daemon) = mutate(&["enable", ORCHARD], Some(rows), updated()).await;
    assert_eq!(output, printed("Enabled skill: synthetic-orchard\n"));
    assert_requests(&daemon, Some(&json!({"enabled": true})));
}

// Refusals.

#[tokio::test]
async fn skills_mutation_put_refusals_print_prefixed_escaped_detail() {
    let detail = json!({"detail": "Skill b4440000 not found\u{1b}[2J"});
    let escaped = "Skill b4440000 not found\\u{1b}[2J\n";
    let cases = [
        (vec!["enable", ORCHARD], 404, "Error enabling skill: "),
        (vec!["disable", ORCHARD], 404, "Error disabling skill: "),
        (
            vec!["meta", "set", ORCHARD, "gobby", "1"],
            422,
            "Error updating skill metadata: ",
        ),
        (
            vec!["meta", "unset", ORCHARD, "category"],
            404,
            "Error updating skill metadata: ",
        ),
    ];
    for (args, status, head) in cases {
        let rows = listing(true, seeded_metadata());
        let (output, daemon) = mutate(&args, Some(rows), Some((status, detail.clone()))).await;
        assert_eq!(output, failed("", &format!("{head}{escaped}")), "{args:?}");
        assert_eq!(daemon.requests().len(), 2, "{args:?}");
    }
}

#[tokio::test]
async fn skills_mutation_other_refusals_keep_client_text() {
    let list_detail = json!({"detail": [{"loc": ["body"], "msg": "bad", "type": "t"}]});
    let cases = [
        // A list-shaped 422 is FastAPI's validation shape: no prefix, the status text.
        (422, list_detail, "daemon returned HTTP 422\n"),
        // Only 404 and 422 take the prefix.
        (500, json!({"detail": "boom\u{1b}"}), "boom\\u{1b}\n"),
        // An object detail is no string detail.
        (404, json!({"detail": {"message": "gone"}}), "gone\n"),
    ];
    for (status, body, stderr) in cases {
        let rows = listing(false, seeded_metadata());
        let (output, daemon) = mutate(&["enable", ORCHARD], Some(rows), Some((status, body))).await;
        assert_eq!(output, failed("", stderr), "{status}");
        assert_eq!(daemon.requests().len(), 2, "{status}");
    }
}

#[tokio::test]
async fn skills_mutation_lookup_refusal_keeps_client_text() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("GET", LIST, 404, json!({"detail": "Not Found"}));
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let output = run(&["enable".into(), ORCHARD.into()], &client).await;
    assert_eq!(output, failed("", "Not Found\n"));
    assert_requests(&daemon, None);
}

// meta get.

async fn get(metadata: Value, key: &str) -> OperatorOutput {
    let (output, daemon) = mutate(
        &["meta", "get", ORCHARD, key],
        Some(listing(true, metadata)),
        None,
    )
    .await;
    assert_requests(&daemon, None);
    output
}

#[tokio::test]
async fn skills_meta_get_prints_null_for_empty_metadata() {
    assert_eq!(get(Value::Null, "category").await, printed("null\n"));
    assert_eq!(get(json!({}), "category").await, printed("null\n"));
}

#[tokio::test]
async fn skills_meta_get_reports_missing_key_on_stdout_with_exit_one() {
    let metadata = json!({"tags": [ORCHARD], "gone": null, "category": "fixture"});
    for key in ["nope", "gone", "tags.0", "category.x", "a\u{1b}"] {
        let expected = format!("Key not found: {}\n", key.replace('\u{1b}', "\\u{1b}"));
        assert_eq!(
            get(metadata.clone(), key).await,
            failed(&expected, ""),
            "{key}"
        );
    }
}

#[tokio::test]
async fn skills_meta_get_prints_scalars_as_python_str() {
    let metadata = json!({
        "no": false, "yes": true, "zero": 0, "empty": "", "half": 2.5,
        "tiny": 1e-7, "huge": 1e16, "neg": i64::MIN,
        "text": "line one\nline two\u{1b}[31m", "a": {"b": {"c": "deep"}}
    });
    for (key, stdout) in [
        ("no", "False\n"),
        ("yes", "True\n"),
        ("zero", "0\n"),
        ("empty", "\n"),
        ("half", "2.5\n"),
        ("tiny", "1e-07\n"),
        ("huge", "1e+16\n"),
        ("neg", "-9223372036854775808\n"),
        ("text", "line one\nline two\\u{1b}[31m\n"),
        ("a.b.c", "deep\n"),
    ] {
        assert_eq!(get(metadata.clone(), key).await, printed(stdout), "{key}");
    }
}

#[tokio::test]
async fn skills_meta_get_prints_containers_as_python_indented_json() {
    // Keys keep the order the daemon sent; floats take Python's repr; non-ASCII escapes.
    let metadata = json!({
        "tags": [ORCHARD, "é"],
        "skillport": {"zz": 1e16, "b": [1e-7, {"y": null, "x": true}], "empty": {}, "none": []}
    });
    assert_eq!(
        get(metadata.clone(), "skillport").await,
        printed(concat!(
            "{\n  \"zz\": 1e+16,\n  \"b\": [\n    1e-07,\n    {\n      \"y\": null,\n",
            "      \"x\": true\n    }\n  ],\n  \"empty\": {},\n  \"none\": []\n}\n",
        )),
    );
    assert_eq!(
        get(metadata, "tags").await,
        printed("[\n  \"synthetic-orchard\",\n  \"\\u00e9\"\n]\n"),
    );
}

// meta set.

async fn set(metadata: Value, key: &str, value: &str) -> (OperatorOutput, MockDaemon) {
    mutate(
        &["meta", "set", ORCHARD, key, value],
        Some(listing(true, metadata)),
        updated(),
    )
    .await
}

#[tokio::test]
async fn skills_meta_set_parses_json_and_keeps_order_of_untouched_keys() {
    let cases = [
        // Replacing a key keeps its place; a new key goes last.
        (
            seeded_metadata(),
            "count",
            "3",
            json!({"tags": [ORCHARD], "category": "fixture", "count": 3}),
        ),
        (
            seeded_metadata(),
            "tags",
            "{\"b\": 1, \"a\": [true, null, 1.0]}",
            json!({"tags": {"b": 1, "a": [true, null, 1.0]}, "category": "fixture"}),
        ),
        // A non-mapping parent is replaced by a mapping, in place.
        (
            seeded_metadata(),
            "tags.inner",
            "\"x\"",
            json!({"tags": {"inner": "x"}, "category": "fixture"}),
        ),
        // Empty metadata starts from an empty mapping and creates the parents.
        (Value::Null, "a.b.c", "1.5", json!({"a": {"b": {"c": 1.5}}})),
        // Text that is not JSON is stored as a string.
        (
            seeded_metadata(),
            "category",
            "{bad",
            json!({"tags": [ORCHARD], "category": "{bad"}),
        ),
        (
            seeded_metadata(),
            "category",
            "NaN is fine",
            json!({"tags": [ORCHARD], "category": "NaN is fine"}),
        ),
        // NaN inside a JSON string is ordinary text.
        (
            seeded_metadata(),
            "category",
            "[\"NaN\", \"-Infinity\"]",
            json!({"tags": [ORCHARD], "category": ["NaN", "-Infinity"]}),
        ),
        // The 64-bit edges are kept exactly.
        (
            json!({}),
            "edges",
            "[18446744073709551615, -9223372036854775808]",
            json!({"edges": [u64::MAX, i64::MIN]}),
        ),
    ];
    for (before, key, value, after) in cases {
        let (output, daemon) = set(before, key, value).await;
        assert_eq!(
            output,
            printed(&format!("Set {key} = {value}\n")),
            "{value}"
        );
        assert_requests(&daemon, Some(&json!({"metadata": after})));
    }
}

#[tokio::test]
async fn skills_meta_set_escapes_terminal_controls_in_its_echo() {
    let (output, daemon) = set(json!({}), "k\u{1b}", "one\ntwo\u{1b}[2J").await;
    assert_eq!(output, printed("Set k\\u{1b} = one\ntwo\\u{1b}[2J\n"));
    assert_requests(
        &daemon,
        Some(&json!({"metadata": {"k\u{1b}": "one\ntwo\u{1b}[2J"}})),
    );
}

#[tokio::test]
async fn skills_meta_set_refuses_values_python_cannot_store() {
    // Python's json.loads takes these, and its write then fails with the row unchanged.
    for (value, stderr) in [
        ("NaN", NOT_FINITE),
        ("Infinity", NOT_FINITE),
        ("[1, NaN]", NOT_FINITE),
        ("{\"a\": {\"b\": -Infinity}}", NOT_FINITE),
        ("1e400", NOT_FINITE),
        ("[-1e400]", NOT_FINITE),
        ("\"\\ud800\"", SURROGATE),
        ("[\"x\\udc00\"]", SURROGATE),
        ("123456789012345678901234567890", OUT_OF_RANGE),
        ("18446744073709551616", OUT_OF_RANGE),
        ("{\"a\": [-9223372036854775809]}", OUT_OF_RANGE),
    ] {
        let (output, daemon) = set(seeded_metadata(), "category", value).await;
        assert_eq!(output, failed("", stderr), "{value}");
        assert_requests(&daemon, None);
    }
    // After `--` a leading dash is a value, so `-Infinity` reaches the same refusal.
    let (output, daemon) = mutate(
        &["meta", "set", ORCHARD, "category", "--", "-Infinity"],
        Some(listing(true, seeded_metadata())),
        None,
    )
    .await;
    assert_eq!(output, failed("", NOT_FINITE));
    assert_requests(&daemon, None);
}

#[tokio::test]
async fn skills_meta_set_refuses_nesting_past_128_containers() {
    // Python stores deeper nesting up to its recursion limit (a named difference).
    let value = format!("{}{}", "[".repeat(129), "]".repeat(129));
    let (output, daemon) = set(seeded_metadata(), "category", &value).await;
    assert_eq!(
        output,
        failed(
            "",
            "Error updating skill metadata: value nests too deeply\n"
        )
    );
    assert_requests(&daemon, None);
}

fn nested_list(depth: usize) -> String {
    format!("{}{}", "[".repeat(depth), "]".repeat(depth))
}

#[tokio::test]
async fn skills_meta_set_refuses_a_final_body_past_128_containers() {
    // Each VALUE parses, but the PUT body around it nests 129 deep.
    for (key, value) in [
        ("category", nested_list(127)),
        ("orchard.rows", nested_list(126)),
    ] {
        let (output, daemon) = set(seeded_metadata(), key, &value).await;
        assert_eq!(
            output,
            failed(
                "",
                "Error updating skill metadata: value nests too deeply\n"
            ),
            "{key}"
        );
        assert_requests(&daemon, None);
    }
}

#[tokio::test]
async fn skills_meta_set_sends_a_final_body_of_128_containers() {
    // The daemon's parser refuses 128 (a named gap); this client sends it. The mock cannot
    // parse a body this deep, so only the write itself is checked.
    let value = nested_list(126);
    let (output, daemon) = set(seeded_metadata(), "category", &value).await;
    assert_eq!(output, printed(&format!("Set category = {value}\n")));
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2, "the lookup, then one write");
    assert_eq!(requests[1].method, "PUT");
    assert_eq!(requests[1].target, ROW);
}

// meta unset.

async fn unset(metadata: Value, key: &str) -> (OperatorOutput, MockDaemon) {
    mutate(
        &["meta", "unset", ORCHARD, key],
        Some(listing(true, metadata)),
        updated(),
    )
    .await
}

#[tokio::test]
async fn skills_meta_unset_on_empty_metadata_reports_missing_key_without_write() {
    for metadata in [Value::Null, json!({})] {
        let (output, daemon) = unset(metadata, "category").await;
        assert_eq!(output, printed("Key not found: category\n"));
        assert_requests(&daemon, None);
    }
}

#[tokio::test]
async fn skills_meta_unset_writes_whole_metadata_even_when_nothing_changes() {
    let cases = [
        // A missing key still writes the unchanged mapping, as Python does.
        (seeded_metadata(), "nope", seeded_metadata()),
        (seeded_metadata(), "nope.deeper", seeded_metadata()),
        (seeded_metadata(), "tags.0", seeded_metadata()),
        // The last key leaves an empty mapping, which the daemon stores as NULL.
        (json!({"only": 1}), "only", json!({})),
        // An emptied parent stays.
        (
            json!({"a": {"b": 1}, "z": 2}),
            "a.b",
            json!({"a": {}, "z": 2}),
        ),
        (
            json!({"a": {"b": 1, "c": 2}, "z": [1]}),
            "a.b",
            json!({"a": {"c": 2}, "z": [1]}),
        ),
    ];
    for (before, key, after) in cases {
        let (output, daemon) = unset(before, key).await;
        assert_eq!(output, printed(&format!("Unset {key}\n")), "{key}");
        assert_requests(&daemon, Some(&json!({"metadata": after})));
    }
}
