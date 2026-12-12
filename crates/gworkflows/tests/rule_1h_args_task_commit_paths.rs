use gobby_workflows::condition::helpers::is_helper;
use gobby_workflows::condition::value::Value;
use gobby_workflows::condition::{Args, Cause, Condition, ConditionError, HelperFuture, Scope};
use serde_json::{Value as Json, json};

const TASK_COMMITS: &str = "src/gobby/mcp_proxy/tools/task_commits.py";
const LIFECYCLE_CLOSE: &str = "src/gobby/mcp_proxy/tools/tasks/_lifecycle_close.py";
const RAW_CWD: &str = "run_git_command(['git', 'status'], cwd=project_path)";

struct ArgumentScope {
    event_data: Value,
    tool_input: Value,
}

impl Scope for ArgumentScope {
    fn variable(&self, name: &str) -> Option<Value> {
        match name {
            "event_data" => Some(self.event_data.clone()),
            "tool_input" => Some(self.tool_input.clone()),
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

async fn check_cases(cases: &[(&str, Json, Json, Option<bool>)]) -> Vec<String> {
    let condition = Condition::prepare(
        "task_commit_project_path_allowlist_violation(event_data=event_data, tool_input=tool_input)",
        &is_helper,
    )
    .expect("registered helper prepares");
    let mut failures = Vec::new();
    for (label, event_data, tool_input, expected) in cases {
        let mut scope = ArgumentScope {
            event_data: Value::from_json(event_data).expect("fixture event"),
            tool_input: Value::from_json(tool_input).expect("fixture tool input"),
        };
        let actual = condition.evaluate(&mut scope).await;
        let matched = match (&actual, expected) {
            (Ok(Value::Bool(actual)), Some(expected)) => actual == expected,
            (Err(ConditionError::Deterministic(error)), None) => error.cause == Cause::Helper,
            _ => false,
        };
        if !matched {
            failures.push(format!("{label}: expected {expected:?}, got {actual:?}"));
        }
    }
    failures
}

#[tokio::test]
async fn task_commit_path_guard_matches_python_contract_cases() {
    let cases = [
        (
            "direct argument in task commits",
            json!({"canonical_file_path": format!("/repo/{TASK_COMMITS}")}),
            json!({"file_path": TASK_COMMITS, "new_string":
                "task = task_manager.unlink_commit(resolved_task_id, commit_sha, cwd=project_path)"}),
            Some(true),
        ),
        (
            "nested edit in lifecycle close",
            json!({"canonical_file_path": format!("/repo/{LIFECYCLE_CLOSE}")}),
            json!({"file_path": LIFECYCLE_CLOSE, "edits": [{"old_string": "safe", "new_string":
                "current_commit_sha = normalize_commit_sha(commit_sha, cwd=project_path)"}]}),
            Some(true),
        ),
        (
            "resolver argument supplies the repository path",
            json!({"canonical_file_path": format!("/repo/{TASK_COMMITS}")}),
            json!({"file_path": TASK_COMMITS, "content": r"
                repo_path = resolve_task_repo_path(
                    task_manager=task_manager,
                    project_manager=project_manager,
                    task=task,
                    project_path=project_path,
                )
                task = task_manager.link_commit(resolved_task_id, commit_sha, cwd=repo_path)
            "}),
            Some(false),
        ),
        (
            "task and repository path resolver can return early",
            json!({"canonical_file_path": format!("/repo/{TASK_COMMITS}")}),
            json!({"file_path": TASK_COMMITS, "content": r"
                task_and_repo_path = _get_task_and_repo_path(
                    resolved_task_id, task_id, project_path
                )
                if isinstance(task_and_repo_path, dict):
                    return task_and_repo_path
                _, repo_path = task_and_repo_path
                result = get_task_diff_fn(task_id=resolved_task_id, cwd=repo_path)
            "}),
            Some(false),
        ),
        (
            "unrelated files are outside the guard",
            json!({"canonical_file_path": "/repo/src/gobby/other.py"}),
            json!({"file_path": "src/gobby/other.py", "new_string": RAW_CWD}),
            Some(false),
        ),
    ];
    let failures = check_cases(&cases).await;
    assert!(failures.is_empty(), "{failures:#?}");
}

#[tokio::test]
async fn task_commit_path_guard_returns_a_helper_error_at_the_parser_depth_limit() {
    let source = format!("1{}\n{RAW_CWD}", "+1".repeat(6001));
    let failures = check_cases(&[(
        "resource refusal propagates even with a direct cwd match",
        json!({"canonical_file_path": TASK_COMMITS}),
        json!({"content": source}),
        None,
    )])
    .await;
    assert!(failures.is_empty(), "{failures:#?}");
}

#[tokio::test]
async fn task_commit_path_guard_uses_python_syntax_fallback() {
    let prefixes = [
        (
            "bracket nesting",
            format!("{}1{}\n", "(".repeat(201), ")".repeat(201)),
        ),
        (
            "indentation nesting",
            (0..100)
                .map(|depth| format!("{}if ready:\n", " ".repeat(depth)))
                .collect::<String>()
                + &format!("{}pass\n", " ".repeat(100)),
        ),
        (
            "interpolated-string nesting",
            format!("{}1{}\n", "f'{".repeat(150), "}'".repeat(150)),
        ),
        ("format-spec nesting", "f'{a:{b:{c:{d}}}}'\n".into()),
    ];
    let mut cases = Vec::new();
    for (label, prefix) in prefixes {
        for (fragment, expected) in [(RAW_CWD, true), ("x = project_path\nrun(cwd=x)", false)] {
            cases.push((
                label,
                json!({"canonical_file_path": TASK_COMMITS}),
                json!({"content": format!("{prefix}{fragment}")}),
                Some(expected),
            ));
        }
    }
    cases.push((
        "Python regex control whitespace",
        json!({"canonical_file_path": TASK_COMMITS}),
        json!({"content": "def (\nrun(cwd\x1c=\x1cproject_path)"}),
        Some(true),
    ));
    let failures = check_cases(&cases).await;
    assert!(failures.is_empty(), "{failures:#?}");
}

#[tokio::test]
async fn task_commit_path_guard_uses_canonical_paths_and_write_payloads() {
    let cases = [
        (
            "canonical path list includes legacy lifecycle file",
            json!({"canonical_file_paths": [false, r".\src\gobby\mcp_proxy\tools\_lifecycle_close.py"]}),
            json!({"newText": RAW_CWD}),
            Some(true),
        ),
        (
            "bare list of changes identifies its target and replacement",
            Json::Null,
            json!([{"file_path": TASK_COMMITS, "replacement": RAW_CWD}]),
            Some(true),
        ),
        (
            "write paths take precedence over the singular path",
            json!({}),
            json!({"file_paths": ["src/gobby/other.py"], "file_path": TASK_COMMITS, "newStr": RAW_CWD}),
            Some(false),
        ),
        (
            "old source text does not participate",
            json!({"canonical_file_path": TASK_COMMITS}),
            json!({"old_string": RAW_CWD, "new_text": "run_git_command(cwd=repo_path)"}),
            Some(false),
        ),
        (
            "non-mapping truthy event raises a helper error",
            json!([true]),
            json!({"file_path": TASK_COMMITS, "new_string": RAW_CWD}),
            None,
        ),
        (
            "non-write payload contains no source fragments",
            json!({"canonical_file_path": TASK_COMMITS}),
            json!(RAW_CWD),
            Some(false),
        ),
    ];
    let failures = check_cases(&cases).await;
    assert!(failures.is_empty(), "{failures:#?}");
}

#[tokio::test]
async fn task_commit_path_guard_follows_assignments_and_python_fragments() {
    let fragments = [
        (
            "alias in nested branch",
            "root: str = project_path\nif ready:\n    run_git_command(cwd=root)",
            true,
        ),
        (
            "safe reassignment",
            "root = project_path\nroot = '/repo/resolved'\nrun_git_command(cwd=root)",
            false,
        ),
        (
            "resolver clears a tainted alias",
            "root = project_path\nroot = resolve_task_repo_path(project_path=project_path)\nrun_git_command(cwd=root)",
            false,
        ),
        (
            "nested function sees its own project parameter",
            "def edit(project_path):\n    run_git_command(cwd=project_path)",
            true,
        ),
        (
            "syntax error falls back to direct cwd match",
            "run_git_command(cwd=Path(project_path",
            true,
        ),
        (
            "valid string is not a call",
            r#"example = "run_git_command(cwd=project_path)""#,
            false,
        ),
        (
            "invalid escape in a source literal",
            "x = \"a\\$b\"\nroot = project_path\nrun_git_command(cwd=root)",
            true,
        ),
        (
            "invalid escape in a fragment with return",
            "x = \"a\\$b\"\nroot = project_path\nreturn run_git_command(cwd=root)",
            true,
        ),
        (
            "enclosing statement sees the outer alias before reassignment",
            "root = project_path\nif ready:\n    root = '/safe'\n    run(cwd=root)",
            true,
        ),
        (
            "alias assigned in a branch stays in the branch",
            "if ready:\n    root = project_path\nrun(cwd=root)",
            false,
        ),
        (
            "exception handler tracks its assignments",
            "try:\n    pass\nexcept Error:\n    root = project_path\n    run(cwd=root)",
            true,
        ),
        (
            "match cases do not track assignments",
            "match mode:\n    case 1:\n        root = project_path\n        run(cwd=root)",
            false,
        ),
        (
            "class bodies do not track assignments",
            "class Edit:\n    root = project_path\n    run(cwd=root)",
            false,
        ),
        (
            "tuple assignment marks both names",
            "root, other = project_path, 1\nrun(cwd=other)",
            true,
        ),
        (
            "qualified resolver clears the assigned name",
            "root = self.resolve_task_repo_path(project_path)\nrun(cwd=root)",
            false,
        ),
        (
            "cwd expression uses the unresolved path",
            "run(cwd=str(project_path / 'x'))",
            true,
        ),
        (
            "annotation without value clears the name",
            "project_path: str\nrun(cwd=project_path)",
            false,
        ),
    ];
    let cases = fragments.map(|(label, fragment, expected)| {
        (
            label,
            json!({"canonical_file_path": TASK_COMMITS}),
            json!({"changes": [{"edits": [{"text": fragment}]}]}),
            Some(expected),
        )
    });
    let failures = check_cases(&cases).await;
    assert!(failures.is_empty(), "{failures:#?}");
}
