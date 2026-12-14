use gobby_workflows::condition::helpers::is_helper;
use gobby_workflows::condition::value::{Value, py_eq};
use gobby_workflows::condition::{Args, Cause, Condition, ConditionError, HelperFuture, Scope};

struct ArgumentScope;

impl Scope for ArgumentScope {
    fn variable(&self, _name: &str) -> Option<Value> {
        None
    }

    fn has_function(&self, name: &str) -> bool {
        is_helper(name)
    }

    fn call<'a>(&'a mut self, name: &'a str, _args: Args) -> HelperFuture<'a> {
        panic!("argument-only helper reached the host: {name}");
    }
}

async fn evaluate(source: &str) -> Result<Value, ConditionError> {
    let condition = Condition::prepare(source, &is_helper).expect("registered helper prepares");
    condition.evaluate(&mut ArgumentScope).await
}

fn matches_outcome(actual: &Result<Value, ConditionError>, expected: Option<Value>) -> bool {
    match (actual, expected) {
        (Ok(actual), Some(expected)) => py_eq(actual, &expected).expect("comparable values"),
        (Err(ConditionError::Deterministic(error)), None) => error.cause == Cause::Helper,
        _ => false,
    }
}

#[tokio::test]
async fn normalize_path_replaces_backslashes_without_cleaning() {
    let cases = [
        (r"'project\\src\\file.rs'", Some("project/src/file.rs")),
        (r"'project\\src/mixed.rs'", Some("project/src/mixed.rs")),
        (
            r"p='  project\\\\.\\..\\file.rs  '",
            Some("  project//./../file.rs  "),
        ),
        ("'project/src/file.rs'", Some("project/src/file.rs")),
        ("''", Some("")),
        ("None", None),
        ("12", None),
    ];
    for (arguments, expected) in cases {
        let source = format!("normalize_path({arguments})");
        let actual = evaluate(&source).await;
        assert!(
            matches_outcome(&actual, expected.map(|text| Value::Str(text.into()))),
            "{source}: expected {expected:?}, got {actual:?}"
        );
    }
}

#[tokio::test]
async fn touched_file_paths_prefer_structured_fields_and_keep_first_occurrences() {
    let cases: &[(&str, &[&str])] = &[
        (
            "{'file_paths': ['project/a.py', 'project/b.py'], 'file_path': 'project/ignored.py'}",
            &["project/a.py", "project/b.py"],
        ),
        (
            "{'changes': [{'path': 'project/a.py'}, {'file_path': 'project/b.py'}, {'path': 'project/a.py'}]}",
            &["project/a.py", "project/b.py"],
        ),
        (
            "tool_input={'file_paths': [' b.rs ', None, ' a.rs ', 'b.rs', '', 7]}",
            &["b.rs", "a.rs"],
        ),
        (
            "{'file_paths': [None, '  '], 'file_path': ' single.rs ', 'changes': [{'path': 'ignored.rs'}]}",
            &["single.rs"],
        ),
        (
            "{'file_paths': 'wrong type', 'file_path': ' single.rs '}",
            &["single.rs"],
        ),
        (
            "{'file_paths': ('tuple.rs',), 'file_path': 'fallback.rs'}",
            &["fallback.rs"],
        ),
        (
            "{'file_path': '  ', 'changes': [{'file_path': 'first.rs', 'path': 'ignored.rs'}, {'file_path': '', 'path': 'second.rs'}]}",
            &["first.rs", "second.rs"],
        ),
        (
            "[{'new_path': ' new.rs '}, {'newPath': 'camel.rs'}, {'target_path': 'target.rs'}, {'targetPath': 'last.rs'}, {'path': 'new.rs'}, 7, 'ignored.rs', {}]",
            &["new.rs", "camel.rs", "target.rs", "last.rs"],
        ),
        (r"{'file_path': 'project\\a.rs'}", &[r"project\a.rs"]),
        ("{'changes': ({'path': 'tuple.rs'},)}", &[]),
        ("[None, {}, {'path': 12, 'targetPath': '  '}]", &[]),
        ("{}", &[]),
        ("None", &[]),
        ("'single.rs'", &[]),
    ];
    for (arguments, expected) in cases {
        let source = format!("get_touched_file_paths({arguments})");
        let actual = evaluate(&source).await;
        let paths = Value::List(
            expected
                .iter()
                .map(|path| Value::Str((*path).into()))
                .collect(),
        );
        assert!(
            matches_outcome(&actual, Some(paths)),
            "{source}: expected {expected:?}, got {actual:?}"
        );
    }
}

#[tokio::test]
async fn plan_files_require_markdown_under_a_normalized_config_directory() {
    let cases = [
        ("'project/.gobby/plans/my-plan.md'", Some(true)),
        ("'.claude/plans/design.md'", Some(true)),
        ("'project/.gobby/plans/notes.txt'", Some(false)),
        ("'project/src/main.py'", Some(false)),
        ("''", Some(false)),
        ("'project/docs/plan.md'", Some(false)),
        ("'project/.gobby/plans/x.md', 'claude_code'", Some(true)),
        ("'project/.gobby/plans/x.md', None", Some(true)),
        ("'.codex/plans/plan.md'", Some(true)),
        ("'.codex/config.toml'", Some(false)),
        ("'project/.gobby/notes/plan.md'", Some(true)),
        ("'project/.claude/notes/plan.md'", Some(true)),
        ("'project/.codex/notes/plan.md'", Some(true)),
        ("'project/.factory/notes/plan.md'", Some(true)),
        ("'project/.grok/notes/plan.md'", Some(true)),
        ("'project/.gemini/notes/plan.md'", Some(true)),
        ("file_path='./project//.gobby/./notes/plan.md/'", Some(true)),
        ("'project/.gobby/../docs/plan.md'", Some(false)),
        ("'project/.gobby/drafts/../plan.md'", Some(true)),
        ("'../.gobby/plan.md'", Some(true)),
        ("'project/not.gobby/plan.md'", Some(false)),
        ("'project/.gobby-backup/plan.md'", Some(false)),
        ("'project/.gobby/plan.MD'", Some(false)),
        ("'project/.gobby/.md'", Some(true)),
        (r"'project\\.gobby\\plan.md'", Some(false)),
        ("'project/.gobby/notes.md', source=42", Some(true)),
        ("None", Some(false)),
        ("False", Some(false)),
        ("0", Some(false)),
        ("[]", Some(false)),
        ("7", None),
        ("['project/.gobby/plan.md']", None),
    ];
    for (arguments, expected) in cases {
        let source = format!("is_plan_file({arguments})");
        let actual = evaluate(&source).await;
        assert!(
            matches_outcome(&actual, expected.map(Value::Bool)),
            "{source}: expected {expected:?}, got {actual:?}"
        );
    }
}
