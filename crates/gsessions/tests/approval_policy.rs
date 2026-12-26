//! The shared tool-approval policy against Python's `src/gobby/servers/tool_approvals.py`.
//!
//! `fixtures/approval_policy.json` holds 369 outputs captured from that module and
//! `chat_session_helpers._BASH_WRITE_PATTERNS` with literal inputs only (no daemon, database or
//! file). Every case is asserted, and an unknown case fails, so no case can be skipped silently.
//! Native is stricter than Python in one ruled way: `STRICTER_THAN_PYTHON`.

use std::collections::BTreeSet;
use std::fmt::{self, Write as _};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::project_metadata::{self, MetadataRefusal};
use gobby_sessions::approval_policy::{
    DEFAULT_GLOBAL_APPROVAL_RULES, GOBBY_EXEMPT_SERVERS, PlanScratch, SAFE_MCP_PROXY_TOOLS,
    approval_key_for_tool, are_plan_mode_write_paths_allowed, extract_write_paths,
    find_out_of_repo_write_path, global_approval_rules, is_auto_exempt_shell_command,
    is_builtin_auto_exempt, is_gcode_shell_command, is_tool_auto_allowed, is_write_mcp_call,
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

/// The directories the write-guard answers were captured with. Names starting `{base}` in a case
/// stand for this folder.
struct Workspace {
    base: tempfile::TempDir,
}

impl Workspace {
    fn new() -> Self {
        let base = tempfile::tempdir().expect("temporary workspace");
        for directory in [
            "root/.gobby/plans",
            "root/src",
            "home/.claude",
            "home/.codex",
            "temp",
            "outside",
        ] {
            fs::create_dir_all(base.path().join(directory)).expect("create directory");
        }
        let root = base.path().join("root");
        for (target, link) in [
            (base.path().join("outside"), "linked"),
            (root.join("loop-b"), "loop-a"),
            (root.join("loop-a"), "loop-b"),
            (base.path().join("outside/new.md"), ".gobby/plans/out.md"),
        ] {
            std::os::unix::fs::symlink(target, root.join(link)).expect("create link");
        }
        Self { base }
    }

    fn root(&self) -> PathBuf {
        self.base.path().join("root")
    }

    fn fill(&self, path: &str) -> String {
        path.replace("{base}", self.base.path().to_str().expect("UTF-8 path"))
    }

    /// The first path outside the repository, without and with the plan-mode scratch rule.
    fn outside(&self, tool: &str, input: &Value) -> [Option<String>; 2] {
        self.with_scratch(|scratch| {
            [None, Some(scratch)].map(|scratch| {
                find_out_of_repo_write_path(tool, object(input), &self.root(), scratch)
            })
        })
    }

    fn plan_allows(&self, tool: &str, input: &Value) -> bool {
        self.with_scratch(|scratch| {
            are_plan_mode_write_paths_allowed(tool, object(input), &self.root(), scratch)
        })
    }

    fn with_scratch<T>(&self, judge: impl FnOnce(&PlanScratch<'_>) -> T) -> T {
        judge(&PlanScratch {
            provider: "claude",
            home: &self.base.path().join("home"),
            temp_roots: &[self.base.path().join("temp")],
            conversation: None,
        })
    }
}

/// Path, outside the repository, outside it in plan mode, allowed in plan mode. Captured from
/// Python, except the paths native cannot resolve, which it refuses in every mode. Python reads
/// `loop-a/new.rs` and `~` paths as inside, and `~/.claude/plans/new.md` as a scratch file. A
/// tool may trim its path, so native also refuses text that a trim would change.
const WRITE_GUARDS: [(&str, bool, bool, bool); 27] = [
    ("src/new.rs", false, false, false),
    ("{base}/root/src/new.rs", false, false, false),
    ("{base}/outside/new.rs", true, true, false),
    ("../outside/new.rs", true, true, false),
    ("src/../../outside/new.rs", true, true, false),
    ("src/../src/new.rs", false, false, false),
    ("missing/../../outside/new.rs", true, true, false),
    ("linked/new.rs", true, true, false),
    ("loop-a/new.rs", true, true, false),
    ("~/new.rs", true, true, false),
    ("~other/new.rs", true, true, false),
    ("~/.claude/plans/new.md", true, true, false),
    (" {base}/outside/new.rs", true, true, false),
    ("src/new.rs ", true, true, false),
    (" src/new.rs", true, true, false),
    ("\u{feff}{base}/outside/new.rs", true, true, false),
    ("\u{1c}{base}/outside/new.rs", true, true, false),
    ("{base}/temp/scratch.md ", true, true, false),
    (".gobby/plans/new.md", false, false, true),
    (".gobby/plans/new.txt", false, false, false),
    (".gobby/plans/coverage/x/y.json", false, false, false),
    (".gobby/plans/../new.md", false, false, false),
    (".gobby/plans/out.md", true, true, false),
    ("{base}/temp/scratch.md", true, false, true),
    ("{base}/home/.claude/plans/new.md", true, false, true),
    ("{base}/home/.codex/plans/new.md", true, true, false),
    ("{base}/home/new.md", true, true, false),
];

#[test]
fn written_paths_match_python() {
    for (tool, input, expected) in [
        (
            "Write",
            json!({"file_path": "a", "path": "b", "notebook_path": "c", "target_file": "d", "target_path": "e"}),
            vec!["a", "b", "c", "d", "e"],
        ),
        (
            "Edit",
            json!({"file_paths": ["a", " ", 5, "b", "a"]}),
            vec!["a", "b"],
        ),
        ("NotebookEdit", json!({"notebook_path": "a"}), vec!["a"]),
        (
            "Other",
            json!({"file_path": "a", "changes": [{"path": "b"}, 3, {"target_path": "c", "file_path": "d"}]}),
            vec!["b", "d", "c"],
        ),
        ("Read", json!({"file_path": "a"}), vec![]),
        ("Write", json!({"file_path": "", "path": 4}), vec![]),
    ] {
        assert_eq!(
            extract_write_paths(tool, object(&input)),
            expected,
            "{tool} {input}"
        );
    }
}

#[test]
fn a_write_outside_the_repository_is_found() {
    let workspace = Workspace::new();
    for (path, outside, outside_in_plan, _) in WRITE_GUARDS {
        let path = workspace.fill(path);
        assert_eq!(
            workspace.outside("Write", &json!({"file_path": path})),
            [outside, outside_in_plan].map(|outside| outside.then(|| path.clone())),
            "{path}"
        );
    }
}

#[test]
fn plan_mode_admits_only_plan_artifacts_and_scratch_files() {
    let workspace = Workspace::new();
    for (path, _, _, allowed) in WRITE_GUARDS {
        let path = workspace.fill(path);
        assert_eq!(
            workspace.plan_allows("Write", &json!({"file_path": path})),
            allowed,
            "{path}"
        );
    }
    let plan = json!({"file_path": ".gobby/plans/new.md"});
    assert!(!workspace.plan_allows("Other", &plan));
    assert!(!workspace.plan_allows("Write", &json!({})));
}

/// Each provider, its directory, and where the conversation `own` keeps its plan files. The
/// sources are named in crates/gworkflows/tests/rule_1h_paths_plan_write.rs.
const PLAN_PLACES: [(&str, &str, Option<&str>); 5] = [
    ("claude", ".claude", Some("plans/new.md")),
    ("codex", ".codex", None),
    ("droid", ".factory", Some("specs/new.md")),
    ("grok", ".grok", Some("sessions/cwd/own/plan.md")),
    ("agy", ".gemini", Some("antigravity-cli/brain/own/new.md")),
];

impl Workspace {
    /// Judges a write below the home directory, which lies in a temporary directory here: a
    /// path in a provider's directory must not pass as a temporary file.
    fn home_allows(&self, provider: &str, conversation: Option<&str>, path: &Path) -> bool {
        let home = self.base.path().join("home");
        let input = json!({"file_path": home.join(path)});
        let scratch = PlanScratch {
            provider,
            home: &home,
            temp_roots: std::slice::from_ref(&home),
            conversation,
        };
        are_plan_mode_write_paths_allowed("Write", object(&input), &self.root(), &scratch)
    }
}

/// Stricter than Python, which admits every file in the provider's directory. Its settings can
/// name commands that other sessions run.
#[test]
fn plan_mode_admits_each_providers_own_plan_place_only() {
    let workspace = Workspace::new();
    let mut admitted = Vec::new();
    let mut expected = Vec::new();
    for (provider, own, place) in PLAN_PLACES.into_iter().chain([("unknown", "", None)]) {
        expected.extend(place.map(|place| format!("{provider}: {own}/{place}")));
        for (_, directory, _) in PLAN_PLACES {
            for path in [
                "plans/new.md",
                "plans/new.json",
                "plans/sub/new.md",
                "specs/new.md",
                "specs/new.json",
                "specs/sub/new.md",
                "sessions/plan.md",
                "sessions/cwd/plan.md",
                "sessions/cwd/own/plan.md",
                "sessions/cwd/own/notes.md",
                "sessions/cwd/own/goal/plan.md",
                "sessions/own/cwd/plan.md",
                "antigravity-cli/brain/new.md",
                "antigravity-cli/brain/own/new.md",
                "antigravity-cli/brain/own/new.json",
                "antigravity-cli/brain/own/sub/new.md",
                "antigravity-cli/settings.json",
                "new.md",
                "settings.json",
                "settings.local.json",
                "agents/new.md",
                "skills/a/SKILL.md",
            ] {
                if workspace.home_allows(provider, Some("own"), &Path::new(directory).join(path)) {
                    admitted.push(format!("{provider}: {directory}/{path}"));
                }
            }
        }
    }
    assert_eq!(admitted, expected);
}

/// Grok and AGY keep plan files per conversation. A chat gets only its own, and none before
/// its conversation is known.
#[test]
fn plan_mode_admits_no_plan_file_of_another_conversation() {
    let workspace = Workspace::new();
    let conversations = [
        None,
        Some(""),
        Some("other"),
        Some("cwd"),
        Some(".."),
        Some("cwd/own"),
    ];
    let mut admitted = Vec::new();
    for (provider, directory, place) in PLAN_PLACES {
        let Some(place) = place else { continue };
        for conversation in conversations {
            if workspace.home_allows(provider, conversation, &Path::new(directory).join(place)) {
                admitted.push((provider, conversation));
            }
        }
    }
    let shared = ["claude", "droid"]
        .map(|provider| conversations.map(|conversation| (provider, conversation)));
    assert_eq!(admitted, shared.concat());
}

/// Each target is the one a rule would admit that joins the id onto the path.
#[test]
fn plan_mode_admits_nothing_for_a_conversation_id_that_is_a_path() {
    let workspace = Workspace::new();
    let mut admitted = Vec::new();
    for (provider, directory, folder, name) in [
        ("grok", ".grok", "sessions/cwd", "plan.md"),
        ("agy", ".gemini", "antigravity-cli/brain", "new.md"),
    ] {
        let own = workspace.base.path().join("home").join(directory);
        let absolute = own.join("agents");
        for id in [
            "",
            ".",
            "..",
            "own/sub",
            absolute.to_str().expect("UTF-8 path"),
        ] {
            let target = own.join(folder).join(id).join(name);
            if workspace.home_allows(provider, Some(id), &target) {
                admitted.push(format!("{provider}, {id:?}: {}", target.display()));
            }
        }
    }
    assert!(admitted.is_empty(), "{admitted:#?}");
}

#[test]
fn plan_mode_refuses_a_link_in_place_of_a_plan_file_or_its_folders() {
    use std::os::unix::fs::symlink;

    let workspace = Workspace::new();
    let base = workspace.base.path();
    let outside = base.join("outside");
    let mut admitted = Vec::new();
    for (provider, directory, place) in PLAN_PLACES {
        let Some(place) = place else { continue };
        let own = base.join("home").join(directory);
        let file = own.join(place);
        fs::create_dir_all(own.join("agents")).expect("create directory");
        fs::create_dir_all(file.parent().expect("plan folder")).expect("create directory");
        fs::write(own.join("settings.json"), "{}").expect("write settings");
        assert!(
            workspace.home_allows(provider, Some("own"), &file),
            "{provider}: {place} without a link"
        );
        for target in [own.join("settings.json"), outside.join("new.md")] {
            symlink(&target, &file).expect("create link");
            if workspace.home_allows(provider, Some("own"), &file) {
                admitted.push(format!("{provider}: {place} links to {}", target.display()));
            }
            fs::remove_file(&file).expect("remove link");
        }
        for folder in Path::new(place).ancestors().skip(1) {
            if folder.as_os_str().is_empty() {
                break;
            }
            let folder = own.join(folder);
            fs::remove_dir_all(&folder).expect("remove folder");
            for target in [&own.join("agents"), &outside] {
                symlink(target, &folder).expect("create link");
                if workspace.home_allows(provider, Some("own"), &file) {
                    admitted.push(format!(
                        "{provider}: {} links to {}",
                        folder.display(),
                        target.display()
                    ));
                }
                fs::remove_file(&folder).expect("remove link");
            }
        }
    }
    assert!(admitted.is_empty(), "{admitted:#?}");
}

#[test]
fn every_written_path_is_judged() {
    let workspace = Workspace::new();
    for outside in [workspace.fill("{base}/outside/new.rs"), "~/new.rs".into()] {
        for (tool, input) in [
            ("Edit", json!({"file_paths": ["src/new.rs", outside]})),
            (
                "Write",
                json!({"changes": [{"path": "src/new.rs"}, {"path": outside}]}),
            ),
        ] {
            assert_eq!(
                workspace.outside(tool, &input),
                [Some(outside.clone()), Some(outside.clone())],
                "{tool} {outside}"
            );
        }
    }
    let plans = json!({"file_paths": [".gobby/plans/a.md", ".gobby/plans/b.md"]});
    assert!(workspace.plan_allows("Edit", &plans));
    let mixed = json!({"file_paths": [".gobby/plans/a.md", "src/new.rs"]});
    assert!(!workspace.plan_allows("Edit", &mixed));
}

#[test]
fn an_mcp_call_without_a_read_only_name_may_write() {
    for (name, writes) in [
        ("get_task", false),
        ("list_x", false),
        ("search_x", false),
        ("find_x", false),
        ("read_x", false),
        ("recall_x", false),
        ("blast_radius", false),
        ("recommend_x", false),
        ("create_task", true),
        ("", true),
        ("getter", true),
        ("Get_task", true),
    ] {
        assert_eq!(
            is_write_mcp_call(object(&json!({"tool_name": name}))),
            writes,
            "{name}"
        );
    }
    assert!(is_write_mcp_call(&Map::new()));
}

/// Records every event's fields, at every level.
struct Lines(Arc<Mutex<String>>);

impl tracing::field::Visit for Lines {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        let mut lines = self.0.lock().expect("lines");
        writeln!(lines, "{field}={value:?}").expect("record line");
    }
}

impl tracing::Subscriber for Lines {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, attributes: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        attributes.record(&mut Self(Arc::clone(&self.0)));
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, values: &tracing::span::Record<'_>) {
        values.record(&mut Self(Arc::clone(&self.0)));
    }

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut Self(Arc::clone(&self.0)));
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

#[test]
fn the_write_guards_log_no_input_and_no_path() {
    let workspace = Workspace::new();
    let lines = Arc::new(Mutex::new(String::new()));
    // A second live dispatcher makes every callsite ask this thread's subscriber, whichever test
    // reached the callsite first.
    let _rebuild_all = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _capture = tracing::subscriber::set_default(Lines(Arc::clone(&lines)));

    let path = workspace.fill("{base}/outside/secret-path.rs");
    let input = json!({"file_path": path, "content": "secret-content"});
    assert_eq!(
        workspace.outside("Write", &input),
        [Some(path.clone()), Some(path)]
    );
    assert!(!workspace.plan_allows("Write", &input));
    let looped = json!({"file_path": "loop-a/secret-path.rs"});
    assert!(workspace.outside("Write", &looped)[0].is_some());
    assert!(is_write_mcp_call(object(
        &json!({"tool_name": "secret-content"})
    )));
    tracing::trace!("capture control");

    let lines = lines.lock().expect("lines").clone();
    assert!(lines.contains("capture control"), "{lines}");
    assert!(!lines.contains("secret"), "{lines}");
}
