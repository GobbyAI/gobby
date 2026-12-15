use gobby_workflows::condition::helpers::is_helper;
use gobby_workflows::condition::value::Value;
use gobby_workflows::condition::{Args, Cause, Condition, ConditionError, HelperFuture, Scope};
use serde_json::{Value as Json, json};

const HELPER: &str = "claimed_task_source_code_write";

struct ArgumentScope {
    tool_input: Value,
    event_data: Value,
}

impl Scope for ArgumentScope {
    fn variable(&self, name: &str) -> Option<Value> {
        match name {
            "tool_input" => Some(self.tool_input.clone()),
            "event_data" => Some(self.event_data.clone()),
            _ => None,
        }
    }

    fn has_function(&self, name: &str) -> bool {
        is_helper(name)
    }

    fn call<'a>(&'a mut self, name: &'a str, _args: Args) -> HelperFuture<'a> {
        panic!("argument-only helper reached the host: {name}");
    }
}

async fn evaluate(
    condition: &Condition,
    tool_input: &Json,
    event_data: &Json,
) -> Result<Value, ConditionError> {
    condition
        .evaluate(&mut ArgumentScope {
            tool_input: Value::from_json(tool_input).expect("fixture tool input"),
            event_data: Value::from_json(event_data).expect("fixture event"),
        })
        .await
}

#[tokio::test]
async fn source_write_uses_touched_paths_then_canonical_fallback() {
    let cases = [
        ("null input", Json::Null, Json::Null, true),
        ("empty input", json!({}), Json::Null, true),
        (
            "input without path",
            json!({"content": "text"}),
            Json::Null,
            true,
        ),
        ("scalar input", json!("notes.md"), Json::Null, true),
        (
            "blank canonical path",
            json!({}),
            json!({"canonical_file_path": " \t "}),
            true,
        ),
        (
            "non-string canonical path",
            json!({}),
            json!({"canonical_file_path": 5}),
            true,
        ),
        (
            "non-dict event is ignored",
            json!({"file_path": "notes.md"}),
            json!([true]),
            false,
        ),
        ("no path and non-dict event", json!({}), json!(true), true),
        (
            "only canonical source path",
            json!({}),
            json!({"canonical_file_path": " src/a.py "}),
            true,
        ),
        (
            "only canonical doc path",
            json!({}),
            json!({"canonical_file_path": " notes.md "}),
            false,
        ),
        (
            "canonical plural ignored",
            json!({}),
            json!({"canonical_file_paths": ["notes.md"]}),
            true,
        ),
        (
            "explicit doc path wins",
            json!({"file_path": "notes.md"}),
            json!({"canonical_file_path": "src/a.py"}),
            false,
        ),
        (
            "explicit path list wins",
            json!({"file_paths": ["a.py", "b.py"], "file_path": "ignored.py"}),
            Json::Null,
            true,
        ),
        (
            "list precedence changes classification",
            json!({"file_paths": ["notes.md"], "file_path": "ignored.py"}),
            Json::Null,
            false,
        ),
        (
            "empty path list falls back to singular",
            json!({"file_paths": [null, " "], "file_path": "notes.md"}),
            Json::Null,
            false,
        ),
        (
            "all explicit paths empty uses canonical",
            json!({"file_paths": [null, " "], "file_path": ""}),
            json!({"canonical_file_path": "notes.md"}),
            false,
        ),
        (
            "mixed touched paths",
            json!({"file_paths": ["notes.md", "src/a.rs"]}),
            Json::Null,
            true,
        ),
        (
            "change paths and duplicate",
            json!({"changes": [{"path": "a.py"}, {"file_path": "b.py"}, {"path": "a.py"}]}),
            Json::Null,
            true,
        ),
        (
            "bare changes are write paths",
            json!([{"path": "notes.md"}, {"targetPath": "second.md"}]),
            Json::Null,
            false,
        ),
    ];
    let condition = Condition::prepare(&format!("{HELPER}(tool_input, event_data)"), &is_helper)
        .expect("registered helper prepares");
    let mut failures = Vec::new();
    for (label, tool_input, event_data, expected) in cases {
        let actual = evaluate(&condition, &tool_input, &event_data).await;
        if !matches!(actual, Ok(Value::Bool(value)) if value == expected) {
            failures.push(format!("{label}: expected {expected}, got {actual:?}"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[tokio::test]
async fn source_write_normalizes_paths_before_checking_basename_and_suffix() {
    let cases = [
        (".py", false),
        ("..py", false),
        ("...module.py", true),
        ("a.py/", true),
        ("a.py/..", false),
        ("dir.py/readme", false),
        ("src/temp/../a.py", true),
        ("a.py/../Makefile", true),
        (" \x1csrc/a.py\x1f\t", true),
        ("Makefile.txt", false),
        ("MAKEFILE", false),
        ("src/a.PY", false),
        ("src/a.r", true),
        ("src/a.R", true),
        ("src/a.py.", false),
        ("notes.md", false),
        ("settings.toml", false),
        ("Dockerfile.snapshot", false),
        ("Jenkinsfile", false),
        ("build.tf", false),
    ];
    let condition = Condition::prepare(&format!("{HELPER}(tool_input=tool_input)"), &is_helper)
        .expect("registered helper prepares");
    let mut failures = Vec::new();
    for (path, expected) in cases {
        let actual = evaluate(&condition, &json!({"file_path": path}), &Json::Null).await;
        if !matches!(actual, Ok(Value::Bool(value)) if value == expected) {
            failures.push(format!("{path:?}: expected {expected}, got {actual:?}"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[tokio::test]
async fn source_write_recognizes_the_full_python_source_inventory() {
    let suffixes: [&str; 65] = [
        ".py", ".rs", ".js", ".jsx", ".ts", ".tsx", ".mjs", ".cjs", ".html", ".css", ".scss",
        ".sass", ".less", ".vue", ".svelte", ".astro", ".go", ".java", ".kt", ".kts", ".scala",
        ".groovy", ".c", ".h", ".cpp", ".hpp", ".cc", ".hh", ".cxx", ".hxx", ".cs", ".fs", ".fsx",
        ".swift", ".m", ".mm", ".rb", ".php", ".phtml", ".pl", ".pm", ".lua", ".r", ".R", ".jl",
        ".ex", ".exs", ".erl", ".hrl", ".hs", ".lhs", ".ml", ".mli", ".sql", ".graphql", ".gql",
        ".proto", ".thrift", ".sh", ".bash", ".zsh", ".fish", ".ps1", ".bat", ".cmd",
    ];
    let filenames: [&str; 11] = [
        "Makefile",
        "makefile",
        "GNUmakefile",
        "Dockerfile",
        "dockerfile",
        "Containerfile",
        "Rakefile",
        "rakefile",
        "meson.build",
        "SConstruct",
        "SConscript",
    ];
    let condition = Condition::prepare(&format!("{HELPER}(tool_input)"), &is_helper)
        .expect("registered helper prepares");
    let mut failures = Vec::new();
    let paths = suffixes
        .into_iter()
        .map(|suffix| format!("example/source{suffix}"))
        .chain(filenames.into_iter().map(|name| format!("example/{name}")));
    for path in paths {
        let actual = evaluate(&condition, &json!({"file_path": path}), &Json::Null).await;
        if !matches!(actual, Ok(Value::Bool(true))) {
            failures.push(format!("{path}: expected true, got {actual:?}"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[tokio::test]
async fn source_write_preserves_python_argument_binding() {
    let cases = [
        ("(tool_input)", Some(false)),
        (
            "(event_data=event_data, tool_input=tool_input)",
            Some(false),
        ),
        ("(tool_input, event_data=event_data)", Some(false)),
        ("()", None),
        ("(event_data=event_data)", None),
        ("(tool_input, wrong=event_data)", None),
        ("(tool_input, event_data, event_data)", None),
    ];
    let mut failures = Vec::new();
    for (arguments, expected) in cases {
        let condition = Condition::prepare(&format!("{HELPER}{arguments}"), &is_helper)
            .expect("registered helper prepares");
        let actual = evaluate(
            &condition,
            &json!({"file_path": "notes.md"}),
            &json!({"canonical_file_path": "src/a.py"}),
        )
        .await;
        let matched = match (&actual, expected) {
            (Ok(Value::Bool(actual)), Some(expected)) => *actual == expected,
            (Err(ConditionError::Deterministic(error)), None) => error.cause == Cause::Helper,
            _ => false,
        };
        if !matched {
            failures.push(format!(
                "{arguments}: expected {expected:?}, got {actual:?}"
            ));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
