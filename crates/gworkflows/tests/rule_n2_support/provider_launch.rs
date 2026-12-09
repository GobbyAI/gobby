use gobby_workflows::normalize::python_source::{
    DepthLimit, ModuleAst, PythonSourceError, parse_module, parse_module_with_parser,
};
use gobby_workflows::normalize::{
    LaunchVerdict as Verdict, PythonParser as Parser, provider_launch_verdict,
};
use ruff_python_parser::{ParseOptions, parse_unchecked};
use serde_json::Value;

type Launch = fn(tool: &str, command: &str, initial_depth: usize, parse: Parser) -> Verdict;
const LAUNCH: Option<Launch> = Some(provider_launch_verdict);
const LAUNCH_ENTRY: &str = "gobby.hooks.provider_launch_guard.blocks_direct_provider_launch";
const DIRECT_ROW: &str = "entry-blocks_direct_provider_launch";
const PYTHON_314: &str = include_str!("../fixtures/rule_n2/python_source_3_14.json");
const PYTHON_313: &str = include_str!("../fixtures/rule_n2/python_source_3_13.json");
/// Lane-local waivers for verdicts stricter than Python's guard.
const PARSE_REFUSAL: &str = "provider-launch.inline-python-parse-refusal";
const SHORT_LOOPS: &str = "provider-launch.zsh-short-loops";

fn require_launch() -> Launch {
    LAUNCH.expect("missing RULE-N2 provider launch guard")
}

/// A row that departs from Python's verdict cites a waiver entry the lane holds.
fn waived(id: &str) {
    let fixture: Value =
        serde_json::from_str(include_str!("../fixtures/rule_n2/waivers.json")).expect("waivers");
    let entries = fixture["waivers"].as_array().expect("waiver entries");
    assert!(
        entries.iter().any(|entry| entry["id"] == id),
        "missing lane waiver {id}"
    );
}

fn nested_repeat(count: usize) -> String {
    "repeat 1 ".repeat(count) + "echo sample"
}

fn oracle_case<'a>(rows: &'a Value, collection: &str, id: &str) -> &'a Value {
    rows[collection]
        .as_array()
        .expect("recorded oracle rows")
        .iter()
        .find(|row| row["id"] == id)
        .unwrap_or_else(|| panic!("missing oracle row {id}"))
}

fn launch_args<'a>(oracle: &'a Value, id: &str) -> (&'a str, &'a str, bool) {
    let row = oracle_case(oracle, "vectors", id);
    assert_eq!(row["entry"], LAUNCH_ENTRY);
    let args = &row["input"]["args"];
    (
        args[0].as_str().expect("recorded tool"),
        args[1]["command"].as_str().expect("recorded command"),
        row["expect"].as_bool().expect("recorded verdict"),
    )
}

fn python_fixture(data: &str, version: &str) -> Value {
    let oracle: Value = serde_json::from_str(data).expect("recorded Python fixture");
    assert_eq!(oracle["cpython_version"], version);
    oracle
}

fn inline_python(source: &str) -> String {
    format!("python3 -c '{}'", source.replace('\'', "'\"'\"'"))
}

fn process_call(command: &str) -> String {
    let arguments: Vec<_> = command.split_whitespace().collect();
    let argv = serde_json::to_string(&arguments).expect("serialize inert argv");
    format!("import subprocess\nsubprocess.run({argv})")
}

fn injected_ruff_rejection(source: &str) -> Result<ModuleAst, PythonSourceError> {
    parse_module_with_parser(source, |_, mode| {
        parse_unchecked("def (:", ParseOptions::from(mode))
    })
}

fn injected_resource_failure(_: &str) -> Result<ModuleAst, PythonSourceError> {
    Err(PythonSourceError::Resource)
}

#[test]
fn provider_launch_vectors_equal() {
    let launch = require_launch();
    let oracle = crate::normalization_oracle();
    let ordinary = [
        DIRECT_ROW,
        "hand-provider_launch_guard.blocks_direct_provider_launch",
    ];
    let known_bad = [
        ("known-bad-vector-1f79ed390d5a", "known-bad-1f79ed390d5a"),
        ("known-bad-vector-b95a55516a5c", "known-bad-b95a55516a5c"),
    ];
    let recorded_count = oracle["vectors"]
        .as_array()
        .expect("normalization vectors")
        .iter()
        .filter(|row| row["entry"] == LAUNCH_ENTRY)
        .count();
    assert_eq!(recorded_count, ordinary.len() + known_bad.len());
    for id in ordinary {
        let (tool, command, blocked) = launch_args(&oracle, id);
        let expected = if blocked {
            Verdict::DirectLaunch
        } else {
            Verdict::Allow
        };
        assert_eq!(launch(tool, command, 0, parse_module), expected, "{id}");
    }

    let registry: Value = serde_json::from_str(include_str!(
        "../../../../tests/contracts/rules_known_bad.json"
    ))
    .expect("D18 registry");
    for (vector_id, registry_id) in known_bad {
        let (tool, command, python_observed) = launch_args(&oracle, vector_id);
        let row = oracle_case(&registry, "rows", registry_id);
        assert_eq!(row["entry"], LAUNCH_ENTRY, "{registry_id}");
        assert_eq!(row["input"], command, "{registry_id}");
        assert_eq!(row["python_observed"], python_observed, "{registry_id}");
        let correct = row["correct"].as_bool().expect("D18 corrected verdict");
        assert!(correct, "{registry_id}: corrected verdict must block");
        assert_eq!(
            launch(tool, command, 0, parse_module) != Verdict::Allow,
            correct,
            "{vector_id}: D18 corrected verdict"
        );
    }

    let (tool, direct, _) = launch_args(&oracle, DIRECT_ROW);
    for (command, expected) in [
        (format!("sh -c '{direct}'"), Verdict::DirectLaunch),
        (format!("printf '%s' '{direct}'"), Verdict::Allow),
        (inline_python(&process_call(direct)), Verdict::DirectLaunch),
        (inline_python("print('sample')"), Verdict::Allow),
    ] {
        assert_eq!(
            launch(tool, &command, 0, parse_module),
            expected,
            "{command}"
        );
    }

    // Python's guard reads through one for/foreach loop at the head of a command.
    for (command, expected) in [
        (format!("for x (1) sh -c '{direct}'"), Verdict::DirectLaunch),
        (
            format!("foreach x (1) sh -c '{direct}'"),
            Verdict::DirectLaunch,
        ),
        (
            format!("echo '{direct}' | for x (1) sh"),
            Verdict::DirectLaunch,
        ),
        ("for x (1) echo sample".to_owned(), Verdict::Allow),
        ("foreach x (1) echo sample".to_owned(), Verdict::Allow),
        ("echo sample | for x (1) sh".to_owned(), Verdict::Allow),
    ] {
        assert_eq!(
            launch(tool, &command, 0, parse_module),
            expected,
            "{command}"
        );
    }

    // Python's guard read no repeat loop or nested loop and allowed these.
    waived(SHORT_LOOPS);
    for command in [
        format!("repeat 1 sh -c '{direct}'"),
        format!("echo '{direct}' | repeat 1 sh"),
        format!("for x (1) for x (1) sh -c '{direct}'"),
    ] {
        assert_eq!(
            launch(tool, &command, 0, parse_module),
            Verdict::DirectLaunch,
            "{command}"
        );
    }

    // A fed-stdin source Python's guard parses keeps its launch verdict.
    let body = process_call(direct);
    for command in [
        format!("printf '%s\\n' '{body}' | python3"),
        format!("python3 <<< '{body}'"),
        format!("python3 <<'EOF'\n{body}\nEOF"),
    ] {
        assert_eq!(
            launch(tool, &command, 0, parse_module),
            Verdict::DirectLaunch,
            "{command}"
        );
    }

    // A fed-stdin source keeps Python's allow, even where Ruff cannot parse it.
    for command in [
        "printf '%s\\n' 'import os' | python3",
        "python3 <<< 'def (:'",
        "python3 <<'EOF'\ndef (:\nEOF",
    ] {
        assert_eq!(
            launch(tool, command, 0, parse_module),
            Verdict::Allow,
            "{command}"
        );
    }
}

#[test]
fn provider_launch_refuses_unknown_shell() {
    let launch = require_launch();
    assert_eq!(
        launch("Bash", "echo 'unclosed", 0, parse_module),
        Verdict::OpaqueShell
    );
    assert_eq!(
        launch("Bash", "echo sample", 25, parse_module),
        Verdict::LaunchDepth
    );
    assert_eq!(
        launch(
            "Bash",
            &format!("echo {}", "x".repeat(131_072)),
            0,
            parse_module
        ),
        Verdict::InspectedLength
    );

    let shallow = inline_python("print(1)");
    assert_eq!(launch("Bash", &shallow, 0, parse_module), Verdict::Allow);
    assert_eq!(
        launch("Bash", &shallow, 0, injected_resource_failure),
        Verdict::Python(PythonSourceError::Resource)
    );
}

#[test]
fn launch_refuses_any_ruff_parse_error() {
    let launch = require_launch();
    let oracle = python_fixture(PYTHON_314, "3.14.3");
    let invalid = oracle_case(&oracle, "rows", "invalid-module");
    let accepted = oracle_case(&oracle, "rows", "ordinary-module");
    assert_eq!(invalid["mode"], "exec");
    assert_eq!(invalid["result"], "SyntaxError");
    assert_eq!(accepted["mode"], "exec");
    assert_eq!(accepted["result"], "accepted");
    let invalid = invalid["source"].as_str().expect("recorded invalid module");
    let accepted = accepted["source"].as_str().expect("recorded valid module");
    let Err(syntax @ PythonSourceError::Syntax { .. }) = parse_module(invalid) else {
        panic!("Ruff must reject the invalid module with a syntax reason");
    };
    let Err(injected @ PythonSourceError::Syntax { .. }) = injected_ruff_rejection(accepted) else {
        panic!("injected Ruff error must have a syntax reason");
    };
    // Python's guard allowed the CPython SyntaxError.
    waived(PARSE_REFUSAL);
    let accepted_command = inline_python(accepted);
    assert_eq!(
        launch("Bash", &inline_python(invalid), 0, parse_module),
        Verdict::Python(syntax)
    );
    assert_eq!(
        launch("Bash", &accepted_command, 0, parse_module),
        Verdict::Allow
    );
    assert_eq!(
        launch("Bash", &accepted_command, 0, injected_ruff_rejection),
        Verdict::Python(injected)
    );
}

#[test]
fn cpython_rejection_ruff_acceptance_uses_tree_launch() {
    let launch = require_launch();
    let oracle = python_fixture(PYTHON_313, "3.13.12");
    let rejected = oracle_case(&oracle, "rows", "t-string-module");
    assert_eq!(rejected["mode"], "exec");
    assert_eq!(rejected["result"], "SyntaxError");
    let source = rejected["source"]
        .as_str()
        .expect("recorded 3.14-only source");
    let policy_oracle = crate::normalization_oracle();
    let (tool, direct, _) = launch_args(&policy_oracle, DIRECT_ROW);
    let with_launch = format!("{source}\n{}", process_call(direct));
    assert_eq!(
        launch(tool, &inline_python(source), 0, parse_module),
        Verdict::Allow
    );
    assert_eq!(
        launch(tool, &inline_python(&with_launch), 0, parse_module),
        Verdict::DirectLaunch
    );
}

#[test]
fn launch_refuses_cpython_recursion_error_without_abort() {
    let launch = require_launch();
    let oracle = python_fixture(PYTHON_314, "3.14.3");
    for (depth, expected) in [
        (6000, Verdict::Allow),
        (
            6001,
            Verdict::Python(PythonSourceError::Depth {
                limit: DepthLimit::Structure,
            }),
        ),
    ] {
        let id = format!("unary-exec-{depth}");
        let row = oracle_case(&oracle, "rows", &id);
        assert_eq!(row["mode"], "exec");
        assert_eq!(row["result"], "MemoryError");
        assert_eq!(row["builder"]["kind"], "unary_prefix");
        assert_eq!(row["builder"]["count"], depth);
        let source = "-".repeat(depth) + "1";
        assert_eq!(
            launch("Bash", &inline_python(&source), 0, parse_module),
            expected,
            "{id}"
        );
    }
    assert_eq!(
        launch("Bash", &inline_python("print(1)"), 0, parse_module),
        Verdict::Allow
    );
}

#[test]
fn provider_launch_bounds_are_exact() {
    let launch = require_launch();
    for (depth, expected) in [
        (23, Verdict::Allow),
        (24, Verdict::Allow),
        (25, Verdict::LaunchDepth),
    ] {
        assert_eq!(
            launch("Bash", "echo sample", depth, parse_module),
            expected,
            "{depth}"
        );
    }
    // Each short-loop prefix is one launch level; Python's guard allowed both depths.
    waived(SHORT_LOOPS);
    for (count, expected) in [(24, Verdict::Allow), (25, Verdict::LaunchDepth)] {
        assert_eq!(
            launch("Bash", &nested_repeat(count), 0, parse_module),
            expected,
            "{count} nested repeat prefixes"
        );
    }
    // A repeat first makes every later loop list a counted prefix: 24 here, then 25.
    let mixed = "repeat 1 for x (1) ".repeat(12) + "echo sample";
    for (command, expected) in [
        (mixed.clone(), Verdict::Allow),
        (format!("repeat 1 {mixed}"), Verdict::LaunchDepth),
    ] {
        assert_eq!(
            launch("Bash", &command, 0, parse_module),
            expected,
            "mixed repeat and for prefixes"
        );
    }
    for (length, expected) in [
        (131_071, Verdict::Allow),
        (131_072, Verdict::Allow),
        (131_073, Verdict::InspectedLength),
    ] {
        // The inspection counts Unicode code points in the words, excluding shell spacing.
        let command = format!("echo {}", "é".repeat(length - "echo".len()));
        assert_eq!(
            launch("Bash", &command, 0, parse_module),
            expected,
            "{length}"
        );
    }
    // The bound counts the words a loop head leaves, as Python's guard read them: a repeat
    // loop keeps its keyword and count, and a for list of two or more names keeps its keyword
    // and names. A single-name head loop is unwrapped and its name is not counted.
    let repeat = |count: usize| format!("repeat {} true", "A".repeat(count));
    let two_names = |count: usize| format!("for a {} (x) true", "b".repeat(count - 1));
    let one_name = format!("for {} (x) true", "x".repeat(131_073));
    for (label, command, expected) in [
        ("repeat 131072", repeat(131_062), Verdict::Allow),
        ("repeat 131073", repeat(131_063), Verdict::InspectedLength),
        ("two names 131072", two_names(131_048), Verdict::Allow),
        (
            "two names 131073",
            two_names(131_049),
            Verdict::InspectedLength,
        ),
        ("one name", one_name, Verdict::Allow),
    ] {
        assert_eq!(
            launch("Bash", &command, 0, parse_module),
            expected,
            "{label} counted code points"
        );
    }
}
