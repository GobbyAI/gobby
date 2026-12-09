use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    Unavailable,
}

type Outcome = Result<Value, Failure>;

// Green supplies a lexical synthetic path-fact adapter. The strings in these
// fixtures name no real files and shell-tool inputs are classified, never run.
#[path = "rule_1h_support/paths_native.rs"]
mod native;

fn run(helper: &str, input: &Value) -> Outcome {
    match native::run(helper, input, None) {
        Some(Ok(value)) => Ok(value),
        Some(Err(_)) | None => Err(Failure::Unavailable),
    }
}

fn check(helper: &str, input: Value, expected: Value) {
    assert_eq!(run(helper, &input), Ok(expected), "{helper}: {input}");
}

#[test]
fn write_scope_checks_all_resolved_paths() {
    // condition_helpers_paths.py:29-71; directories are project-relative.
    for (paths, allowed) in [
        (
            json!([
                "/synthetic/project/docs/a.md",
                "/synthetic/project/docs/b.md"
            ]),
            true,
        ),
        (
            json!([
                "/synthetic/project/docs/a.md",
                "/synthetic/project/other/b.md"
            ]),
            false,
        ),
        (json!([]), false),
    ] {
        check(
            "write_paths_within",
            json!({"project": "/synthetic/project", "paths": paths, "dirs": ["docs"]}),
            json!(allowed),
        );
    }
}

#[test]
fn write_path_patterns_anchor_at_project_or_home() {
    // condition_helpers_paths.py:74-93. Every path must fullmatch.
    for (pattern, paths, matched) in [
        (
            "./docs/.*[.]md",
            json!([
                "/synthetic/project/docs/a.md",
                "/synthetic/project/docs/b.md"
            ]),
            true,
        ),
        (
            "./docs/.*[.]md",
            json!([
                "/synthetic/project/docs/a.md",
                "/synthetic/project/docs/b.txt"
            ]),
            false,
        ),
        ("./docs/.*[.]md", json!([]), false),
        (
            "~/notes/.*[.]md",
            json!(["/synthetic/home/notes/a.md"]),
            true,
        ),
    ] {
        check(
            "write_paths_match",
            json!({"project": "/synthetic/project", "home": "/synthetic/home", "paths": paths, "pattern": pattern}),
            json!(matched),
        );
    }
    check(
        "write_paths_match",
        json!({"project": null, "home": "/synthetic/home", "paths": ["/synthetic/project/docs/a.md"], "pattern": "./docs/.*[.]md"}),
        json!(false),
    );
}

const OWN: &str = "/synthetic/workspaces/project/quartz/session-one";
const EPIC: &str = "/synthetic/workspaces/project/quartz/epic-one";
const SOCKET: &str = "/synthetic/sockets/run-one";

#[test]
fn workspace_and_temp_admission_directories_keep_distinct_lists() {
    // condition_helpers_paths.py:100-114; agents/agent_workspaces.py:80-87.
    let variables = json!({
        "_agent_workspace_dir": OWN, "_agent_workspace_epic_dir": EPIC,
        "_agent_srt_socket_root": SOCKET,
    });
    check(
        "agent_workspace_write_dirs",
        variables.clone(),
        json!([OWN, EPIC]),
    );
    check(
        "temp_write_admitted_dirs",
        variables,
        json!([OWN, EPIC, SOCKET]),
    );
    let partial = json!({"_agent_workspace_dir": "", "_agent_workspace_epic_dir": EPIC});
    check("agent_workspace_write_dirs", partial.clone(), json!([EPIC]));
    check("temp_write_admitted_dirs", partial, json!([EPIC]));
}

#[test]
fn workspace_write_policy_covers_own_epic_and_assigned_checkout() {
    // condition_helpers_paths.py:132-167,212-288. Component-wise synthetic paths.
    let checkout = "/synthetic/workspaces/project/quartz/task-one/checkout";
    for (path, refused) in [
        (format!("{OWN}/note.md"), false),
        (format!("{EPIC}/note.md"), false),
        (format!("{checkout}/note.md"), false),
        (
            "/synthetic/workspaces/project/quartz/session-two/note.md".to_owned(),
            true,
        ),
        ("/synthetic/project/note.md".to_owned(), false),
    ] {
        check(
            "agent_workspace_write_violation",
            json!({"root": "/synthetic/workspaces", "task_worktree": checkout,
                "event_data": {"tool_name": "Write"}, "tool_input": {"file_path": path},
                "variables": {"_agent_workspace_dir": OWN, "_agent_workspace_epic_dir": EPIC}}),
            json!(refused),
        );
    }
}

#[test]
fn any_temporary_write_target_is_enough() {
    // condition_helpers_paths.py:296-327; canonical write paths take precedence.
    let temp = "/synthetic/temp/note.md";
    let normal = "/synthetic/project/note.md";
    for (write_paths, touched_paths, expected) in [
        (json!([temp, normal]), json!([]), true),
        (json!([normal]), json!([temp]), false),
        (Value::Null, json!([temp]), true),
        (json!([normal]), json!([]), false),
    ] {
        check(
            "temp_scratchpad_write",
            json!({"temp_dir": "/synthetic/temp", "event_data": {
                "canonical_write_file_paths": write_paths, "canonical_file_paths": touched_paths,
            }, "tool_input": {}}),
            json!(expected),
        );
    }
}

#[test]
fn transcript_classification_requires_write_kind_and_jsonl_under_projects() {
    // condition_helpers_paths.py:343-371. Synthetic configuration roots only.
    for (kind, path, expected) in [
        (
            "write",
            "/synthetic/config/projects/quartz/session.jsonl",
            true,
        ),
        (
            "read",
            "/synthetic/config/projects/quartz/session.jsonl",
            false,
        ),
        (
            "write",
            "/synthetic/config/projects/quartz/session.txt",
            false,
        ),
        ("write", "/synthetic/project/session.jsonl", false),
    ] {
        check(
            "session_transcript_write",
            json!({"config_home": "/synthetic/config", "home": "/synthetic/home",
                "event_data": {"canonical_tool_kind": kind, "canonical_write_file_paths": [path]},
                "tool_input": {}}),
            json!(expected),
        );
    }
}

#[test]
fn docker_policy_classification_is_filename_based() {
    // condition_helpers.py:152-159,253-276.
    for (path, expected) in [
        ("/synthetic/project/Dockerfile", true),
        ("/synthetic/project/compose.dev.yml", true),
        ("/synthetic/project/docs/containers.md", false),
    ] {
        check(
            "touches_docker_policy_path",
            json!({"event_data": {}, "tool_input": {"file_path": path}}),
            json!(expected),
        );
    }
}

#[test]
fn read_targets_resolve_against_the_tool_directory() {
    // workspace_read_targets.py:626-683. Absolute and relative lexical inputs.
    for (file_path, expected) in [
        ("docs/note.md", "/synthetic/project/docs/note.md"),
        ("/synthetic/notes/item.md", "/synthetic/notes/item.md"),
    ] {
        check(
            "tool_read_targets",
            json!({"event_data": {"tool_name": "Read", "cwd": "/synthetic/project"},
                "tool_input": {"file_path": file_path}}),
            json!([[expected, null]]),
        );
    }
    check(
        "tool_read_targets",
        json!({"event_data": {"tool_name": "Bash", "cwd": "/synthetic/project"},
            "tool_input": {"command": "cat /synthetic/project/docs/note.md"}}),
        json!([["/synthetic/project/docs/note.md", null]]),
    );
}

#[test]
fn read_brace_expansion_counts_the_root_word_in_its_budget() {
    // read_path_patterns.py:14,17-56. One root word + 255 alternatives is 256.
    check(
        "brace_read_words",
        json!({"word": "/synthetic/docs/{blue,amber}.md"}),
        json!(["/synthetic/docs/amber.md", "/synthetic/docs/blue.md"]),
    );
    for alternatives in [255, 256] {
        let names: Vec<_> = (0..alternatives).map(|i| format!("row{i}")).collect();
        let word = format!("/synthetic/docs/{{{}}}.md", names.join(","));
        let expected = if alternatives == 255 {
            json!(
                names
                    .iter()
                    .rev()
                    .map(|name| format!("/synthetic/docs/{name}.md"))
                    .collect::<Vec<_>>()
            )
        } else {
            Value::Null
        };
        check("brace_read_words", json!({"word": word}), expected);
    }
}

#[test]
fn read_patterns_preserve_the_first_pattern_component() {
    // read_path_patterns.py:59-89,131-146. No filesystem enumeration.
    check(
        "extglob_read_word",
        json!({"word": "/synthetic/docs/@(blue|amber).md"}),
        json!("/synthetic/docs/*.md"),
    );
    check(
        "resolve_read_target",
        json!({"raw": "docs/*.md", "base": "/synthetic/project"}),
        json!(["/synthetic/project/docs/*.md", 4]),
    );
    for (parts, expected) in [
        (json!(["/", "synthetic", "workspaces", "*.md"]), true),
        (json!(["/", "synthetic", "project", "*.md"]), false),
    ] {
        check(
            "pattern_reaches_root",
            json!({"parts": parts, "root_parts": ["/", "synthetic", "workspaces"]}),
            json!(expected),
        );
    }
}
