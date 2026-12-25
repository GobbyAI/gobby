//! The shared tool-approval policy against Python's `src/gobby/servers/tool_approvals.py`.
//!
//! `fixtures/approval_policy.json` holds 369 outputs captured from that module and
//! `chat_session_helpers._BASH_WRITE_PATTERNS` with literal inputs only (no daemon, database or
//! file). Every case is asserted, and an unknown case fails, so no case can be skipped silently.
//! Native is stricter than Python in one ruled way: `STRICTER_THAN_PYTHON`.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use gobby_core::project_metadata::{self, MetadataRefusal};
use gobby_sessions::approval_policy::{
    DEFAULT_GLOBAL_APPROVAL_RULES, GOBBY_EXEMPT_SERVERS, SAFE_MCP_PROXY_TOOLS,
    approval_key_for_tool, global_approval_rules, is_auto_exempt_shell_command,
    is_builtin_auto_exempt, is_gcode_shell_command, is_tool_auto_allowed,
    load_project_approval_rules, matches_allowlist, matches_bash_write_pattern,
    normalize_approved_tool_keys, normalize_stored_approval_key, sanitize_approval_rules,
};
use serde_json::{Map, Value, json};

const FIXTURE: &str = include_str!("fixtures/approval_policy.json");
const CASE_COUNT: usize = 369;

fn cases() -> Vec<Value> {
    let fixture: Value = serde_json::from_str(FIXTURE).expect("fixture parses");
    fixture["cases"].as_array().expect("cases array").clone()
}

fn named(function: &str) -> Vec<Value> {
    let rows: Vec<Value> = cases()
        .into_iter()
        .filter(|case| case["fn"] == function)
        .collect();
    assert!(!rows.is_empty(), "no oracle rows for {function}");
    rows
}

fn text(value: &Value) -> &str {
    value.as_str().expect("string argument")
}

fn object(value: &Value) -> &Map<String, Value> {
    value.as_object().expect("object argument")
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("array argument")
        .iter()
        .map(|item| text(item).to_owned())
        .collect()
}

fn constant(name: &str) -> Vec<String> {
    let case = cases()
        .into_iter()
        .find(|case| case["const"] == name)
        .unwrap_or_else(|| panic!("no oracle row for {name}"));
    strings(&case["out"])
}

/// COORD-26908-N1: the captured commands Python exempts and native sends to the human.
const STRICTER_THAN_PYTHON: [&str; 3] = [
    "/usr/local/bin/gcode grep -w x",
    "env A=1 B=2 gcode search x",
    "gcode search x 2>/dev/null",
];

/// Python's answer, or `false` for a command of the ruled difference, which joins `ruled`.
fn ruled_exemption(case: &Value, input: &Map<String, Value>, ruled: &mut Vec<String>) -> bool {
    let python = case["out"] == json!(true);
    match input.get("command").and_then(Value::as_str) {
        Some(command) if STRICTER_THAN_PYTHON.contains(&command) => {
            assert!(python, "Python does not exempt {case}");
            ruled.push(command.to_owned());
            false
        }
        _ => python,
    }
}

fn sorted(values: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = values.iter().map(|value| (*value).to_owned()).collect();
    out.sort();
    out
}

#[test]
fn every_oracle_case_is_known() {
    let known = [
        "sanitize_approval_rules",
        "normalize_stored_approval_key",
        "normalize_approved_tool_keys",
        "approval_key_for_tool",
        "is_builtin_auto_exempt",
        "is_gcode_shell_command",
        "is_auto_exempt_shell_command",
        "bash_write_pattern",
        "matches_allowlist",
        "is_tool_auto_allowed",
        "get_global_approval_rules",
    ];
    let constants = [
        "SAFE_MCP_PROXY_TOOLS",
        "GOBBY_EXEMPT_SERVERS",
        "DEFAULT_GLOBAL_APPROVAL_RULES",
    ];
    let all = cases();
    assert_eq!(all.len(), CASE_COUNT);
    for case in &all {
        assert!(case.get("error").is_none(), "Python raised for {case}");
        let function = case["fn"].as_str();
        let name = case["const"].as_str();
        assert!(
            function.is_some_and(|f| known.contains(&f))
                || name.is_some_and(|c| constants.contains(&c)),
            "unknown oracle case {case}"
        );
    }
}

#[test]
fn constants_match_python() {
    assert_eq!(
        sorted(SAFE_MCP_PROXY_TOOLS),
        constant("SAFE_MCP_PROXY_TOOLS")
    );
    assert_eq!(
        sorted(GOBBY_EXEMPT_SERVERS),
        constant("GOBBY_EXEMPT_SERVERS")
    );
    // Order is kept: Python returns the tuple as written.
    let defaults: Vec<String> = DEFAULT_GLOBAL_APPROVAL_RULES
        .iter()
        .map(|rule| (*rule).to_owned())
        .collect();
    assert_eq!(defaults, constant("DEFAULT_GLOBAL_APPROVAL_RULES"));
}

#[test]
fn published_global_rules_replace_the_defaults() {
    for case in named("get_global_approval_rules") {
        let stored = case["args"].as_array().expect("args array").first();
        assert_eq!(
            global_approval_rules(stored),
            strings(&case["out"]),
            "{case}"
        );
    }
}

#[test]
fn sanitize_approval_rules_trims_dedupes_and_keeps_order() {
    for case in named("sanitize_approval_rules") {
        let rules = case["args"][0].as_array().map(Vec::as_slice);
        assert_eq!(
            sanitize_approval_rules(rules),
            strings(&case["out"]),
            "{case}"
        );
    }
}

#[test]
fn normalize_stored_approval_key_matches_python() {
    for case in named("normalize_stored_approval_key") {
        let key = text(&case["args"][0]);
        assert_eq!(
            normalize_stored_approval_key(key),
            text(&case["out"]),
            "{case}"
        );
    }
}

#[test]
fn normalize_approved_tool_keys_matches_python() {
    for case in named("normalize_approved_tool_keys") {
        let keys = case["args"][0]
            .as_array()
            .map(|keys| keys.iter().map(text).collect::<Vec<_>>())
            .unwrap_or_default();
        let expected: BTreeSet<String> = strings(&case["out"]).into_iter().collect();
        assert_eq!(normalize_approved_tool_keys(keys), expected, "{case}");
    }
}

#[test]
fn approval_key_for_tool_matches_python() {
    for case in named("approval_key_for_tool") {
        let key = approval_key_for_tool(text(&case["args"][0]), object(&case["args"][1]));
        assert_eq!(key, text(&case["out"]), "{case}");
    }
}

#[test]
fn bash_write_pattern_matches_python() {
    for case in named("bash_write_pattern") {
        let command = text(&case["args"][0]);
        assert_eq!(
            matches_bash_write_pattern(command),
            case["out"] == json!(true),
            "{case}"
        );
    }
}

#[test]
fn gcode_shell_detection_matches_python_but_for_the_ruled_difference() {
    let mut ruled = Vec::new();
    for case in named("is_gcode_shell_command") {
        let input = object(&case["args"][0]);
        let expected = ruled_exemption(&case, input, &mut ruled);
        assert_eq!(is_gcode_shell_command(input), expected, "{case}");
    }
    assert_eq!(ruled, STRICTER_THAN_PYTHON);
    ruled.clear();
    for case in named("is_auto_exempt_shell_command") {
        let input = object(&case["args"][0]);
        let expected = ruled_exemption(&case, input, &mut ruled);
        assert_eq!(is_auto_exempt_shell_command(input), expected, "{case}");
    }
    assert_eq!(ruled, STRICTER_THAN_PYTHON);
}

#[test]
fn builtin_exemptions_match_python_but_for_the_ruled_difference() {
    let mut ruled = Vec::new();
    for case in named("is_builtin_auto_exempt") {
        let input = object(&case["args"][1]);
        let expected = ruled_exemption(&case, input, &mut ruled);
        let exempt = is_builtin_auto_exempt(text(&case["args"][0]), input);
        assert_eq!(exempt, expected, "{case}");
    }
    // Each command was captured under two shell tool names.
    ruled.dedup();
    assert_eq!(ruled, STRICTER_THAN_PYTHON);
}

/// The commands that are exempt as a plain `Bash` call.
fn exempt<'a>(commands: &[&'a str]) -> Vec<&'a str> {
    commands
        .iter()
        .copied()
        .filter(|command| is_builtin_auto_exempt("Bash", object(&json!({"command": command}))))
        .collect()
}

/// COORD-26908-N1: the shell would expand, redirect or run something else, so a human decides.
#[test]
fn a_gcode_command_the_shell_would_change_goes_to_the_human() {
    let commands = [
        // Substitution and expansion, bare or inside double quotes.
        "gcode search $(id)",
        r#"gcode search "$(id)""#,
        "gcode search `id`",
        r#"gcode search "`id`""#,
        "gcode search $HOME",
        r#"gcode search "$HOME""#,
        // Single quotes that quote nothing: inside double quotes, closed, or escaped.
        r#"gcode search "it's $HOME""#,
        r#"gcode search "'$HOME'""#,
        "gcode search 'a'$HOME",
        r"gcode search \'$HOME\'",
        r#"gcode search "\$HOME""#,
        // A backslash is literal in single quotes, and in double quotes it escapes `"` and `\`.
        r"gcode search 'a\'$HOME",
        r#"gcode search "a\"'$HOME'""#,
        r#"gcode search "a\\" "'$HOME'""#,
        // The first word is not written exactly `gcode`.
        "/usr/local/bin/gcode search x",
        "./gcode search x",
        "'gcode' search x",
        r#""gcode" search x"#,
        r"\gcode search x",
        "g'code' search x",
        "gcode\rsearch x",
        "\rgcode search x",
        "env gcode search x",
        "env A=1 gcode search x",
        // Redirections the write patterns let through.
        "gcode search x 2>/dev/null",
        "gcode search x 2> err",
        "gcode search x <in",
        "gcode search x <<<word",
        "gcode search <(id)",
        // zsh runs the command in both.
        "gcode search =(id)",
        "gcode search *(e:id:)",
    ];
    assert_eq!(exempt(&commands), [""; 0]);
}

/// Python sends these to the human too. The write patterns also match a quoted `>` that
/// follows a letter.
#[test]
fn a_gcode_command_python_already_refuses_goes_to_the_human() {
    let commands = [
        "A=1 gcode search x",
        "gcode search x > out",
        "gcode search x >> log",
        "gcode grep '<T>'",
    ];
    assert_eq!(exempt(&commands), [""; 0]);
}

#[test]
fn a_plain_gcode_command_stays_exempt() {
    let commands = [
        "gcode",
        "gcode search foo",
        "  gcode\toutline src/a.py",
        "gcode grep '$HOME'",
        "gcode grep '$(id)'",
        "gcode grep '`id`'",
        "gcode grep '<T'",
        r#"gcode grep "<T""#,
        "gcode grep '2>x'",
        "gcode grep 'f(x)'",
        r#"gcode grep "f(x)""#,
        // These change only the arguments, and any argument is exempt.
        "gcode outline src/*.py",
        "gcode outline src/a?.py",
        "gcode outline src/[ab].py",
        "gcode outline ~/a.py",
        "gcode outline src/{a,b}.py",
        // An apostrophe in double quotes and an escaped quote open no quotation.
        r#"gcode grep "it's" '$HOME'"#,
        r#"gcode grep \" '$HOME'"#,
    ];
    assert_eq!(exempt(&commands), commands);
}

#[test]
fn matches_allowlist_follows_posix_fnmatch() {
    for case in named("matches_allowlist") {
        let matched = matches_allowlist(text(&case["args"][0]), &strings(&case["args"][1]));
        assert_eq!(matched, case["out"] == json!(true), "{case}");
    }
}

#[test]
fn is_tool_auto_allowed_resolves_builtin_session_project_then_global() {
    for case in named("is_tool_auto_allowed") {
        let kwargs = &case["kwargs"];
        let allowed = is_tool_auto_allowed(
            text(&case["args"][0]),
            object(&case["args"][1]),
            &strings(&kwargs["session_rules"]),
            &strings(&kwargs["project_rules"]),
            &strings(&kwargs["global_rules"]),
        );
        assert_eq!(allowed, case["out"] == json!(true), "{case}");
    }
}

fn project_marker(contents: &str) -> (tempfile::TempDir, PathBuf) {
    let project = tempfile::tempdir().expect("temporary project");
    let directory = project.path().join(".gobby");
    fs::create_dir(&directory).expect("create metadata directory");
    let marker = directory.join("project.json");
    fs::write(&marker, contents).expect("write project metadata");
    (project, marker)
}

#[test]
fn project_approvals_refuse_malformed_metadata() {
    let (project, _) = project_marker("{");
    assert_eq!(
        load_project_approval_rules(project.path(), Duration::ZERO),
        Err(MetadataRefusal::Malformed)
    );
}

#[test]
fn project_approvals_refuse_non_object_metadata() {
    let (project, _) = project_marker("[]");
    assert_eq!(
        load_project_approval_rules(project.path(), Duration::ZERO),
        Err(MetadataRefusal::NotObject)
    );
}

#[cfg(unix)]
#[test]
fn project_approvals_refuse_unreadable_metadata() {
    use std::io::ErrorKind;
    use std::os::unix::fs::PermissionsExt;

    struct RestorePermissions(fs::File, fs::Permissions);

    impl Drop for RestorePermissions {
        fn drop(&mut self) {
            let _ = self.0.set_permissions(self.1.clone());
        }
    }

    let (project, marker) = project_marker("{}");
    let file = fs::File::open(marker).expect("open project metadata");
    let permissions = file.metadata().expect("metadata permissions").permissions();
    let restore = RestorePermissions(file, permissions);
    restore
        .0
        .set_permissions(fs::Permissions::from_mode(0o000))
        .expect("make metadata unreadable");
    assert_eq!(
        load_project_approval_rules(project.path(), Duration::ZERO),
        Err(MetadataRefusal::Unreadable(ErrorKind::PermissionDenied))
    );
}

#[test]
fn project_approvals_refuse_after_the_lock_budget() {
    let (project, _) = project_marker("{}");
    let _guard =
        project_metadata::lock(project.path(), Duration::ZERO).expect("hold metadata lock");
    assert_eq!(
        load_project_approval_rules(project.path(), Duration::from_millis(20)),
        Err(MetadataRefusal::LockDeadline)
    );
}

#[cfg(unix)]
#[test]
fn project_approvals_refuse_pending_recovery() {
    use std::os::unix::fs::DirBuilderExt;

    let (project, _) = project_marker("{}");
    let recovery = project.path().join(".gobby/.project-update-recovery");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&recovery)
        .expect("create recovery directory");
    fs::write(recovery.join("pending.json"), "{}").expect("seed pending recovery");
    assert_eq!(
        load_project_approval_rules(project.path(), Duration::ZERO),
        Err(MetadataRefusal::PendingRecovery)
    );
}

#[test]
fn absent_project_metadata_has_no_approval_rules() {
    let project = tempfile::tempdir().expect("temporary project");
    assert_eq!(
        load_project_approval_rules(project.path(), Duration::ZERO),
        Ok(Vec::new())
    );
    fs::create_dir(project.path().join(".gobby")).expect("create metadata directory");
    assert_eq!(
        load_project_approval_rules(project.path(), Duration::ZERO),
        Ok(Vec::new())
    );
}

#[test]
fn project_approvals_keep_valid_rules_and_ignore_misshapen_rules() {
    let (project, marker) =
        project_marker(r#"{"tool_approvals":{"allow":[" tool:Edit ","tool:Edit",2]}}"#);
    assert_eq!(
        load_project_approval_rules(project.path(), Duration::ZERO),
        Ok(vec!["tool:Edit".to_owned(), "2".to_owned()])
    );
    for metadata in [
        "{}",
        r#"{"tool_approvals":[]}"#,
        r#"{"tool_approvals":{"allow":true}}"#,
    ] {
        fs::write(&marker, metadata).expect("write metadata");
        assert_eq!(
            load_project_approval_rules(project.path(), Duration::ZERO),
            Ok(Vec::new()),
            "{metadata}"
        );
    }
}
