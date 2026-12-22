//! Click's unknown-option suggestion on every operator verb (#27082).
//!
//! Every expected stderr below is Python's, captured from parse-failing argv only
//! (capture_27082.jsonl, sha256 d429506e5bbb8f7a3b9ce71ed2edb33cb01fcb8b4f80a0a2f65867bda3414be0;
//! each row names its capture line). The `close_matches` vectors are `difflib.get_close_matches`
//! results from Python 3.14.3 (difflib_vectors_27082.json, sha256
//! 09d671008665b33d90868dd252057372c7aa08cc9f1bd061315a7d0ffd3bb292).

use super::{close_matches, no_such_option};
use crate::command::comms::{self, Console};
use crate::command::operator::{projects, tasks, OperatorClient, OperatorOutput};
use crate::command::{cron, hooks, mcp_proxy, memory, rules, sessions, skills};
use crate::mock_daemon::MockDaemon;

/// Runs `argv` (group word first) through that group's entry and returns its output, after
/// checking that parsing failed before any daemon request.
async fn invoke(argv: &[&str]) -> OperatorOutput {
    let daemon = MockDaemon::start("operator").await;
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = tempfile::tempdir().expect("isolated working directory");
    let home = tempfile::tempdir().expect("isolated Gobby home");
    let (group, rest) = argv.split_first().expect("group word");
    let rest: Vec<String> = rest.iter().map(ToString::to_string).collect();
    let output = match *group {
        "comms" => comms::run(&rest, &client, &mut Console::scripted("")).await,
        "cron" => cron::run(&rest, cwd.path(), &client).await,
        "hooks" => hooks::run(&rest, cwd.path(), &client).await,
        "mcp-proxy" => mcp_proxy::run(&rest, cwd.path(), &client).await,
        "memory" => memory::run(&rest, cwd.path(), &client).await,
        "projects" => projects::run(&rest, cwd.path(), home.path(), &client).await,
        "rules" => rules::run(&rest, cwd.path(), &client).await,
        "sessions" => sessions::run(&rest, cwd.path(), &client).await,
        "skills" => skills::run(&rest, &client).await,
        "tasks" => tasks::run_recorded(&rest, cwd.path(), &client).await,
        other => panic!("no operator group {other}"),
    };
    assert!(
        daemon.requests().is_empty(),
        "{argv:?} reached the daemon before failing to parse"
    );
    output
}

/// Checks one capture row: exit 2, nothing on stdout, and Python's exact stderr.
async fn check(row: &str, argv: &[&str], stderr: &str) {
    let output = invoke(argv).await;
    assert_eq!(
        (output.exit, output.stdout.as_str(), output.stderr.as_str()),
        (2, "", stderr),
        "capture row {row}"
    );
}

macro_rules! rows {
    ($($(#[$doc:meta])* $row:ident: [$($arg:literal),+] => $stderr:literal;)+) => {
        $(
            $(#[$doc])*
            #[tokio::test]
            async fn $row() {
                check(stringify!($row), &[$($arg),+], $stderr).await;
            }
        )+
    };
}

/// Capture line 98. A control character in the option name is escaped as gclient escapes every
/// untrusted name, and the attached `=value` never reaches stderr. Recorded departure: Python
/// prints `\x1b`, gclient's shared escaper prints `\u{1b}`.
#[tokio::test]
async fn escape_tasks_list() {
    let output = invoke(&["tasks", "list", "--js\u{1b}no=secret"]).await;
    assert!(
        !output.stderr.contains("secret"),
        "attached value leaked: {:?}",
        output.stderr
    );
    assert_eq!(
        (output.exit, output.stdout.as_str(), output.stderr.as_str()),
        (
            2,
            "",
            "Usage: gobby tasks list [OPTIONS]\nTry 'gobby tasks list --help' for help.\n\n\
             Error: No such option '--js\\u{1b}no'. Did you mean '--json'?\n"
        ),
        "capture row escape_tasks_list"
    );
}

/// Capture line 99. A 5,000-character option can reach no candidate and is reported unchanged.
#[tokio::test]
async fn long_tasks_list() {
    let option = format!("--{}", "a".repeat(5000));
    let output = invoke(&["tasks", "list", &option]).await;
    let expected = format!(
        "Usage: gobby tasks list [OPTIONS]\nTry 'gobby tasks list --help' for help.\n\n\
         Error: No such option '{option}'.\n"
    );
    assert_eq!(
        (output.exit, output.stdout.as_str(), output.stderr.as_str()),
        (2, "", expected.as_str()),
        "capture row long_tasks_list"
    );
}

/// `difflib.get_close_matches(word, possibilities)` as Python 3.14.3 returns it.
mod close_matches_vectors {
    use super::close_matches;

    /// Equal scores come out in descending candidate order, whatever the input order.
    #[test]
    fn tie_order() {
        let possibilities = ["--abce", "--abcf", "--abcg", "--abch"];
        assert_eq!(
            close_matches("--abcd", &possibilities),
            ["--abch", "--abcg", "--abcf"]
        );
    }

    #[test]
    fn tie_reverse_input() {
        let possibilities = ["--abch", "--abcg", "--abcf", "--abce"];
        assert_eq!(
            close_matches("--abcd", &possibilities),
            ["--abch", "--abcg", "--abcf"]
        );
    }

    /// A ratio of exactly 0.6 is kept; 0.4 is not.
    #[test]
    fn cutoff_exact() {
        assert_eq!(close_matches("abcde", &["abxyz", "abcxy"]), ["abcxy"]);
    }

    #[test]
    fn cutoff_below() {
        assert!(close_matches("abcde", &["abfgh"]).is_empty());
    }

    #[test]
    fn empty_word() {
        assert!(close_matches("", &["--json", "--all"]).is_empty());
    }

    #[test]
    fn empty_candidate() {
        assert_eq!(close_matches("--x", &["", "--x"]), ["--x"]);
    }

    /// Python compares code points, so `ä` is one element.
    #[test]
    fn non_ascii() {
        assert_eq!(
            close_matches("--n\u{e4}me", &["--name", "--n\u{e4}mes", "--nome"]),
            ["--n\u{e4}mes", "--nome", "--name"]
        );
    }

    #[test]
    fn exact_match_first() {
        assert_eq!(
            close_matches("--json", &["--jsn", "--json", "--jsonl"]),
            ["--json", "--jsonl", "--jsn"]
        );
    }

    /// At 197 characters the word has no popular elements: ratio 0.9949.
    #[test]
    fn autojunk_below_200() {
        let word = format!("--{}", "aab".repeat(65));
        let candidate = format!("--{}", "aba".repeat(65));
        assert_eq!(
            close_matches(&word, &[candidate.as_str()]),
            [candidate.as_str()]
        );
    }

    /// At 200 characters difflib junks the word's popular elements: ratio 0.015.
    #[test]
    fn autojunk_at_200() {
        let word = format!("--{}", "aab".repeat(66));
        let candidate = format!("--{}", "aba".repeat(66));
        assert!(close_matches(&word, &[candidate.as_str()]).is_empty());
    }

    #[test]
    fn more_than_three() {
        let possibilities = ["--stat", "--states", "--stage", "--statex", "--slate"];
        assert_eq!(
            close_matches("--state", &possibilities),
            ["--statex", "--states", "--stat"]
        );
    }
}

/// Click 8.4.2's message forms (`NoSuchOption.format_message`).
mod message_forms {
    use super::no_such_option;

    #[test]
    fn one_match() {
        assert_eq!(
            no_such_option("--jsno", &["--json", "--limit"]),
            "No such option '--jsno'. Did you mean '--json'?"
        );
    }

    /// Several matches are listed sorted, whatever their score order.
    #[test]
    fn several_matches_sorted() {
        assert_eq!(
            no_such_option("--enable", &["--enabled", "--disabled"]),
            "No such option '--enable'. (Did you mean one of: '--disabled', '--enabled'?)"
        );
    }

    #[test]
    fn no_match() {
        assert_eq!(
            no_such_option("--zzzzzz", &["--json"]),
            "No such option '--zzzzzz'."
        );
    }

    /// A single-dash token is a short option in Click and never gets a suggestion.
    #[test]
    fn short_option_never_suggests() {
        assert_eq!(
            no_such_option("-json", &["--json"]),
            "No such option '-json'."
        );
    }
}

/// Close long-option typos: the suggestion is missing before the fix.
mod suggest {
    use super::check;

    rows! {
        // capture line 1
        suggest_comms: ["comms", "--hel"]
            => "Usage: gobby comms [OPTIONS] COMMAND [ARGS]...\nTry 'gobby comms --help' for help.\n\nError: No such option '--hel'. Did you mean '--help'?\n";
        // capture line 2
        suggest_comms_status: ["comms", "status", "--hel"]
            => "Usage: gobby comms status [OPTIONS]\nTry 'gobby comms status --help' for help.\n\nError: No such option '--hel'. Did you mean '--help'?\n";
        // capture line 3
        suggest_comms_channels: ["comms", "channels", "--hel"]
            => "Usage: gobby comms channels [OPTIONS] COMMAND [ARGS]...\nTry 'gobby comms channels --help' for help.\n\nError: No such option '--hel'. Did you mean '--help'?\n";
        // capture line 4
        suggest_comms_channels_list: ["comms", "channels", "list", "--hel"]
            => "Usage: gobby comms channels list [OPTIONS]\nTry 'gobby comms channels list --help' for help.\n\nError: No such option '--hel'. Did you mean '--help'?\n";
        // capture line 5
        suggest_comms_channels_list_default: ["comms", "channels", "list-default", "--hel"]
            => "Usage: gobby comms channels list-default [OPTIONS]\nTry 'gobby comms channels list-default --help' for help.\n\nError: No such option '--hel'. Did you mean '--help'?\n";
        // capture line 6
        suggest_comms_channels_add: ["comms", "channels", "add", "--hel"]
            => "Usage: gobby comms channels add [OPTIONS] CHANNEL_TYPE NAME\nTry 'gobby comms channels add --help' for help.\n\nError: No such option '--hel'. Did you mean '--help'?\n";
        // capture line 7
        suggest_comms_channels_remove: ["comms", "channels", "remove", "--ye"]
            => "Usage: gobby comms channels remove [OPTIONS] NAME\nTry 'gobby comms channels remove --help' for help.\n\nError: No such option '--ye'. (Did you mean one of: '--help', '--yes'?)\n";
        // capture line 8
        suggest_comms_send: ["comms", "send", "--redac"]
            => "Usage: gobby comms send [OPTIONS] CHANNEL_NAME MESSAGE\nTry 'gobby comms send --help' for help.\n\nError: No such option '--redac'. Did you mean '--redact'?\n";
        // capture line 9
        suggest_comms_attach: ["comms", "attach", "--captio"]
            => "Usage: gobby comms attach [OPTIONS] CHANNEL_NAME FILENAME\nTry 'gobby comms attach --help' for help.\n\nError: No such option '--captio'. Did you mean '--caption'?\n";
        // capture line 10
        suggest_cron: ["cron", "--hel"]
            => "Usage: gobby cron [OPTIONS] COMMAND [ARGS]...\nTry 'gobby cron --help' for help.\n\nError: No such option '--hel'. Did you mean '--help'?\n";
        // capture line 11
        suggest_cron_list: ["cron", "list", "--disable"]
            => "Usage: gobby cron list [OPTIONS]\nTry 'gobby cron list --help' for help.\n\nError: No such option '--disable'. (Did you mean one of: '--disabled', '--enabled'?)\n";
        // capture line 12
        suggest_hooks: ["hooks", "--hel"]
            => "Usage: gobby hooks [OPTIONS] COMMAND [ARGS]...\nTry 'gobby hooks --help' for help.\n\nError: No such option '--hel'. Did you mean '--help'?\n";
        // capture line 13
        suggest_hooks_list: ["hooks", "list", "--jso"]
            => "Usage: gobby hooks list [OPTIONS]\nTry 'gobby hooks list --help' for help.\n\nError: No such option '--jso'. Did you mean '--json'?\n";
        // capture line 14
        suggest_hooks_test: ["hooks", "test", "--jso"]
            => "Usage: gobby hooks test [OPTIONS] HOOK_TYPE\nTry 'gobby hooks test --help' for help.\n\nError: No such option '--jso'. (Did you mean one of: '--json', '--source'?)\n";
        // capture line 15
        suggest_hooks_status: ["hooks", "status", "--jso"]
            => "Usage: gobby hooks status [OPTIONS]\nTry 'gobby hooks status --help' for help.\n\nError: No such option '--jso'. Did you mean '--json'?\n";
        // capture line 16
        suggest_hooks_enable: ["hooks", "enable", "--hel"]
            => "Usage: gobby hooks enable [OPTIONS]\nTry 'gobby hooks enable --help' for help.\n\nError: No such option '--hel'. Did you mean '--help'?\n";
        // capture line 17
        suggest_hooks_disable: ["hooks", "disable", "--hel"]
            => "Usage: gobby hooks disable [OPTIONS]\nTry 'gobby hooks disable --help' for help.\n\nError: No such option '--hel'. Did you mean '--help'?\n";
        // capture line 19
        suggest_mcp_proxy: ["mcp-proxy", "--hel"]
            => "Usage: gobby mcp-proxy [OPTIONS] COMMAND [ARGS]...\nTry 'gobby mcp-proxy --help' for help.\n\nError: No such option '--hel'. Did you mean '--help'?\n";
        // capture line 20
        suggest_mcp_proxy_list_servers: ["mcp-proxy", "list-servers", "--jso"]
            => "Usage: gobby mcp-proxy list-servers [OPTIONS]\nTry 'gobby mcp-proxy list-servers --help' for help.\n\nError: No such option '--jso'. Did you mean '--json'?\n";
        // capture line 21
        suggest_mcp_proxy_list_tools: ["mcp-proxy", "list-tools", "--jso"]
            => "Usage: gobby mcp-proxy list-tools [OPTIONS]\nTry 'gobby mcp-proxy list-tools --help' for help.\n\nError: No such option '--jso'. Did you mean '--json'?\n";
        // capture line 22
        suggest_mcp_proxy_get_schema: ["mcp-proxy", "get-schema", "--hel"]
            => "Usage: gobby mcp-proxy get-schema [OPTIONS] SERVER_NAME TOOL_NAME\nTry 'gobby mcp-proxy get-schema --help' for help.\n\nError: No such option '--hel'. Did you mean '--help'?\n";
        // capture line 23
        suggest_mcp_proxy_status: ["mcp-proxy", "status", "--jso"]
            => "Usage: gobby mcp-proxy status [OPTIONS]\nTry 'gobby mcp-proxy status --help' for help.\n\nError: No such option '--jso'. Did you mean '--json'?\n";
        // capture line 24
        suggest_mcp_proxy_list_templates: ["mcp-proxy", "list-templates", "--globa"]
            => "Usage: gobby mcp-proxy list-templates [OPTIONS]\nTry 'gobby mcp-proxy list-templates --help' for help.\n\nError: No such option '--globa'. Did you mean '--global'?\n";
        // capture line 25
        suggest_mcp_proxy_show_template: ["mcp-proxy", "show-template", "--globa"]
            => "Usage: gobby mcp-proxy show-template [OPTIONS] NAME\nTry 'gobby mcp-proxy show-template --help' for help.\n\nError: No such option '--globa'. Did you mean '--global'?\n";
        // capture line 26
        suggest_memory: ["memory", "--hel"]
            => "Usage: gobby memory [OPTIONS] COMMAND [ARGS]...\nTry 'gobby memory --help' for help.\n\nError: No such option '--hel'. Did you mean '--help'?\n";
        // capture line 27
        suggest_memory_stats: ["memory", "stats", "--projec"]
            => "Usage: gobby memory stats [OPTIONS]\nTry 'gobby memory stats --help' for help.\n\nError: No such option '--projec'. Did you mean '--project'?\n";
        // capture line 28
        suggest_memory_graph_counts: ["memory", "graph-counts", "--jso"]
            => "Usage: gobby memory graph-counts [OPTIONS]\nTry 'gobby memory graph-counts --help' for help.\n\nError: No such option '--jso'. Did you mean '--json'?\n";
        // capture line 29
        suggest_projects: ["projects", "--hel"]
            => "Usage: gobby projects [OPTIONS] COMMAND [ARGS]...\nTry 'gobby projects --help' for help.\n\nError: No such option '--hel'. Did you mean '--help'?\n";
        // capture line 30
        suggest_projects_list: ["projects", "list", "--al"]
            => "Usage: gobby projects list [OPTIONS]\nTry 'gobby projects list --help' for help.\n\nError: No such option '--al'. (Did you mean one of: '--all', '--help'?)\n";
        // capture line 31
        suggest_projects_show: ["projects", "show", "--jso"]
            => "Usage: gobby projects show [OPTIONS] PROJECT_REF\nTry 'gobby projects show --help' for help.\n\nError: No such option '--jso'. Did you mean '--json'?\n";
        // capture line 32
        suggest_projects_rename: ["projects", "rename", "--hel"]
            => "Usage: gobby projects rename [OPTIONS] PROJECT_REF NEW_NAME\nTry 'gobby projects rename --help' for help.\n\nError: No such option '--hel'. Did you mean '--help'?\n";
        // capture line 33
        suggest_projects_delete: ["projects", "delete", "--confir"]
            => "Usage: gobby projects delete [OPTIONS] PROJECT_REF\nTry 'gobby projects delete --help' for help.\n\nError: No such option '--confir'. Did you mean '--confirm'?\n";
        // capture line 34
        suggest_projects_purge: ["projects", "purge", "--confir"]
            => "Usage: gobby projects purge [OPTIONS] PROJECT_REF\nTry 'gobby projects purge --help' for help.\n\nError: No such option '--confir'. Did you mean '--confirm'?\n";
        // capture line 35
        suggest_projects_rebind: ["projects", "rebind", "--hel"]
            => "Usage: gobby projects rebind [OPTIONS] PROJECT_REF [PATH]\nTry 'gobby projects rebind --help' for help.\n\nError: No such option '--hel'. Did you mean '--help'?\n";
        // capture line 36
        suggest_projects_repair: ["projects", "repair", "--fi"]
            => "Usage: gobby projects repair [OPTIONS]\nTry 'gobby projects repair --help' for help.\n\nError: No such option '--fi'. Did you mean '--fix'?\n";
        // capture line 37
        suggest_rules: ["rules", "--hel"]
            => "Usage: gobby rules [OPTIONS] COMMAND [ARGS]...\nTry 'gobby rules --help' for help.\n\nError: No such option '--hel'. Did you mean '--help'?\n";
        // capture line 38
        suggest_rules_list: ["rules", "list", "--disable"]
            => "Usage: gobby rules list [OPTIONS]\nTry 'gobby rules list --help' for help.\n\nError: No such option '--disable'. (Did you mean one of: '--disabled', '--enabled'?)\n";
        // capture line 39
        suggest_rules_show: ["rules", "show", "--jso"]
            => "Usage: gobby rules show [OPTIONS] NAME\nTry 'gobby rules show --help' for help.\n\nError: No such option '--jso'. Did you mean '--json'?\n";
        // capture line 40
        suggest_rules_enable: ["rules", "enable", "--hel"]
            => "Usage: gobby rules enable [OPTIONS] NAME\nTry 'gobby rules enable --help' for help.\n\nError: No such option '--hel'. Did you mean '--help'?\n";
        // capture line 41
        suggest_rules_disable: ["rules", "disable", "--hel"]
            => "Usage: gobby rules disable [OPTIONS] NAME\nTry 'gobby rules disable --help' for help.\n\nError: No such option '--hel'. Did you mean '--help'?\n";
        // capture line 42
        suggest_sessions: ["sessions", "--hel"]
            => "Usage: gobby sessions [OPTIONS] COMMAND [ARGS]...\nTry 'gobby sessions --help' for help.\n\nError: No such option '--hel'. Did you mean '--help'?\n";
        // capture line 43
        suggest_sessions_list: ["sessions", "list", "--jso"]
            => "Usage: gobby sessions list [OPTIONS]\nTry 'gobby sessions list --help' for help.\n\nError: No such option '--jso'. (Did you mean one of: '--json', '--source'?)\n";
        // capture line 44
        suggest_sessions_show: ["sessions", "show", "--jso"]
            => "Usage: gobby sessions show [OPTIONS] SESSION_ID\nTry 'gobby sessions show --help' for help.\n\nError: No such option '--jso'. Did you mean '--json'?\n";
        // capture line 45
        suggest_sessions_stats: ["sessions", "stats", "--projec"]
            => "Usage: gobby sessions stats [OPTIONS]\nTry 'gobby sessions stats --help' for help.\n\nError: No such option '--projec'. Did you mean '--project'?\n";
        // capture line 46
        suggest_sessions_approve_dirty_paths: ["sessions", "approve-dirty-paths", "--checkou"]
            => "Usage: gobby sessions approve-dirty-paths [OPTIONS] SESSION_REF PATHS...\nTry 'gobby sessions approve-dirty-paths --help' for help.\n\nError: No such option '--checkou'. Did you mean '--checkout'?\n";
        // capture line 47
        suggest_sessions_restore: ["sessions", "restore", "--al"]
            => "Usage: gobby sessions restore [OPTIONS] [SESSION_REF]\nTry 'gobby sessions restore --help' for help.\n\nError: No such option '--al'. (Did you mean one of: '--all', '--help', '--path'?)\n";
        // capture line 48
        suggest_sessions_summarize: ["sessions", "summarize", "--note"]
            => "Usage: gobby sessions summarize [OPTIONS] [NOTES_ARG]\nTry 'gobby sessions summarize --help' for help.\n\nError: No such option '--note'. Did you mean '--notes'?\n";
        // capture line 49
        suggest_skills: ["skills", "--hel"]
            => "Usage: gobby skills [OPTIONS] COMMAND [ARGS]...\nTry 'gobby skills --help' for help.\n\nError: No such option '--hel'. Did you mean '--help'?\n";
        // capture line 50
        suggest_skills_list: ["skills", "list", "--categor"]
            => "Usage: gobby skills list [OPTIONS]\nTry 'gobby skills list --help' for help.\n\nError: No such option '--categor'. Did you mean '--category'?\n";
        // capture line 51
        suggest_skills_show: ["skills", "show", "--jso"]
            => "Usage: gobby skills show [OPTIONS] NAME\nTry 'gobby skills show --help' for help.\n\nError: No such option '--jso'. Did you mean '--json'?\n";
        // capture line 52
        suggest_skills_doc: ["skills", "doc", "--forma"]
            => "Usage: gobby skills doc [OPTIONS]\nTry 'gobby skills doc --help' for help.\n\nError: No such option '--forma'. Did you mean '--format'?\n";
        // capture line 53
        suggest_skills_meta: ["skills", "meta", "--hel"]
            => "Usage: gobby skills meta [OPTIONS] COMMAND [ARGS]...\nTry 'gobby skills meta --help' for help.\n\nError: No such option '--hel'. Did you mean '--help'?\n";
        // capture line 54
        suggest_skills_enable: ["skills", "enable", "--hel"]
            => "Usage: gobby skills enable [OPTIONS] NAME\nTry 'gobby skills enable --help' for help.\n\nError: No such option '--hel'. Did you mean '--help'?\n";
        // capture line 55
        suggest_skills_disable: ["skills", "disable", "--hel"]
            => "Usage: gobby skills disable [OPTIONS] NAME\nTry 'gobby skills disable --help' for help.\n\nError: No such option '--hel'. Did you mean '--help'?\n";
        // capture line 56
        suggest_skills_meta_get: ["skills", "meta", "get", "--hel"]
            => "Usage: gobby skills meta get [OPTIONS] NAME KEY\nTry 'gobby skills meta get --help' for help.\n\nError: No such option '--hel'. Did you mean '--help'?\n";
        // capture line 57
        suggest_skills_meta_set: ["skills", "meta", "set", "--hel"]
            => "Usage: gobby skills meta set [OPTIONS] NAME KEY VALUE\nTry 'gobby skills meta set --help' for help.\n\nError: No such option '--hel'. Did you mean '--help'?\n";
        // capture line 58
        suggest_skills_meta_unset: ["skills", "meta", "unset", "--hel"]
            => "Usage: gobby skills meta unset [OPTIONS] NAME KEY\nTry 'gobby skills meta unset --help' for help.\n\nError: No such option '--hel'. Did you mean '--help'?\n";
        // capture line 59
        suggest_tasks_list: ["tasks", "list", "--activ"]
            => "Usage: gobby tasks list [OPTIONS]\nTry 'gobby tasks list --help' for help.\n\nError: No such option '--activ'. Did you mean '--active'?\n";
        // capture line 60
        suggest_tasks_ready: ["tasks", "ready", "--fla"]
            => "Usage: gobby tasks ready [OPTIONS]\nTry 'gobby tasks ready --help' for help.\n\nError: No such option '--fla'. Did you mean '--flat'?\n";
        // capture line 61
        suggest_tasks_blocked: ["tasks", "blocked", "--jso"]
            => "Usage: gobby tasks blocked [OPTIONS]\nTry 'gobby tasks blocked --help' for help.\n\nError: No such option '--jso'. Did you mean '--json'?\n";
        // capture line 62
        suggest_tasks_stats: ["tasks", "stats", "--jso"]
            => "Usage: gobby tasks stats [OPTIONS]\nTry 'gobby tasks stats --help' for help.\n\nError: No such option '--jso'. Did you mean '--json'?\n";
        // capture line 63
        suggest_tasks_search: ["tasks", "search", "--all-project"]
            => "Usage: gobby tasks search [OPTIONS] QUERY\nTry 'gobby tasks search --help' for help.\n\nError: No such option '--all-project'. (Did you mean one of: '--all-projects', '--project'?)\n";
        // capture line 64
        suggest_tasks_suggest: ["tasks", "suggest", "--jso"]
            => "Usage: gobby tasks suggest [OPTIONS]\nTry 'gobby tasks suggest --help' for help.\n\nError: No such option '--jso'. Did you mean '--json'?\n";
        // capture line 65
        suggest_tasks_validation_history: ["tasks", "validation-history", "--jso"]
            => "Usage: gobby tasks validation-history [OPTIONS] TASK\nTry 'gobby tasks validation-history --help' for help.\n\nError: No such option '--jso'. Did you mean '--json'?\n";
        // capture line 66
        suggest_tasks_diff: ["tasks", "diff", "--stat"]
            => "Usage: gobby tasks diff [OPTIONS] TASK\nTry 'gobby tasks diff --help' for help.\n\nError: No such option '--stat'. Did you mean '--stats'?\n";
        // capture line 67
        suggest_tasks_doctor: ["tasks", "doctor", "--hel"]
            => "Usage: gobby tasks doctor [OPTIONS]\nTry 'gobby tasks doctor --help' for help.\n\nError: No such option '--hel'. Did you mean '--help'?\n";
        // capture line 69
        group_eq_comms: ["comms", "--hepl=1"]
            => "Usage: gobby comms [OPTIONS] COMMAND [ARGS]...\nTry 'gobby comms --help' for help.\n\nError: No such option '--hepl'. Did you mean '--help'?\n";
        // capture line 71
        group_eq_cron: ["cron", "--hepl=1"]
            => "Usage: gobby cron [OPTIONS] COMMAND [ARGS]...\nTry 'gobby cron --help' for help.\n\nError: No such option '--hepl'. Did you mean '--help'?\n";
        // capture line 73
        group_eq_hooks: ["hooks", "--hepl=1"]
            => "Usage: gobby hooks [OPTIONS] COMMAND [ARGS]...\nTry 'gobby hooks --help' for help.\n\nError: No such option '--hepl'. Did you mean '--help'?\n";
        // capture line 75
        group_eq_mcp_proxy: ["mcp-proxy", "--hepl=1"]
            => "Usage: gobby mcp-proxy [OPTIONS] COMMAND [ARGS]...\nTry 'gobby mcp-proxy --help' for help.\n\nError: No such option '--hepl'. Did you mean '--help'?\n";
        // capture line 77
        group_eq_memory: ["memory", "--hepl=1"]
            => "Usage: gobby memory [OPTIONS] COMMAND [ARGS]...\nTry 'gobby memory --help' for help.\n\nError: No such option '--hepl'. Did you mean '--help'?\n";
        // capture line 79
        group_eq_projects: ["projects", "--hepl=1"]
            => "Usage: gobby projects [OPTIONS] COMMAND [ARGS]...\nTry 'gobby projects --help' for help.\n\nError: No such option '--hepl'. Did you mean '--help'?\n";
        // capture line 81
        group_eq_rules: ["rules", "--hepl=1"]
            => "Usage: gobby rules [OPTIONS] COMMAND [ARGS]...\nTry 'gobby rules --help' for help.\n\nError: No such option '--hepl'. Did you mean '--help'?\n";
        // capture line 83
        group_eq_sessions: ["sessions", "--hepl=1"]
            => "Usage: gobby sessions [OPTIONS] COMMAND [ARGS]...\nTry 'gobby sessions --help' for help.\n\nError: No such option '--hepl'. Did you mean '--help'?\n";
        // capture line 85
        group_eq_skills: ["skills", "--hepl=1"]
            => "Usage: gobby skills [OPTIONS] COMMAND [ARGS]...\nTry 'gobby skills --help' for help.\n\nError: No such option '--hepl'. Did you mean '--help'?\n";
        // capture line 95
        multi_cron_list: ["cron", "list", "--enable"]
            => "Usage: gobby cron list [OPTIONS]\nTry 'gobby cron list --help' for help.\n\nError: No such option '--enable'. (Did you mean one of: '--disabled', '--enabled'?)\n";
        // capture line 96
        multi_tasks_list: ["tasks", "list", "--clam"]
            => "Usage: gobby tasks list [OPTIONS]\nTry 'gobby tasks list --help' for help.\n\nError: No such option '--clam'. (Did you mean one of: '--claimed', '--limit', '--unclaimed'?)\n";
        // capture line 97
        eq_tasks_list: ["tasks", "list", "--jsno=1"]
            => "Usage: gobby tasks list [OPTIONS]\nTry 'gobby tasks list --help' for help.\n\nError: No such option '--jsno'. Did you mean '--json'?\n";
    }
}

/// Found work F1-F4: each row fails before the fix.
mod found {
    use super::check;

    rows! {
        // capture line 100
        f1_tasks_list: ["tasks", "list", "-xyz"]
            => "Usage: gobby tasks list [OPTIONS]\nTry 'gobby tasks list --help' for help.\n\nError: No such option '-x'.\n";
        // capture line 101
        f1_projects_list: ["projects", "list", "-xyz"]
            => "Usage: gobby projects list [OPTIONS]\nTry 'gobby projects list --help' for help.\n\nError: No such option '-x'.\n";
        // capture line 102
        f1_mcp_proxy_list_servers: ["mcp-proxy", "list-servers", "-xyz"]
            => "Usage: gobby mcp-proxy list-servers [OPTIONS]\nTry 'gobby mcp-proxy list-servers --help' for help.\n\nError: No such option '-x'.\n";
        // capture line 103
        f1_sessions_list: ["sessions", "list", "-xyz"]
            => "Usage: gobby sessions list [OPTIONS]\nTry 'gobby sessions list --help' for help.\n\nError: No such option '-x'.\n";
        // capture line 104
        f2_tasks_list: ["tasks", "list", "--help=x"]
            => "Error: Option '--help' does not take a value.\n";
        // capture line 105
        f2_cron: ["cron", "--help=x"]
            => "Error: Option '--help' does not take a value.\n";
        // capture line 106
        f2_rules: ["rules", "--help=x"]
            => "Error: Option '--help' does not take a value.\n";
        // capture line 107
        f2_projects: ["projects", "--help=x"]
            => "Error: Option '--help' does not take a value.\n";
        // capture line 108
        f2_mcp_proxy: ["mcp-proxy", "--help=x"]
            => "Error: Option '--help' does not take a value.\n";
        // capture line 109
        f2_sessions: ["sessions", "--help=x"]
            => "Error: Option '--help' does not take a value.\n";
        // capture line 110
        f3_tasks_list: ["tasks", "list", "-"]
            => "Usage: gobby tasks list [OPTIONS]\nTry 'gobby tasks list --help' for help.\n\nError: Got unexpected extra argument (-)\n";
        // capture line 111
        f3_tasks_ready: ["tasks", "ready", "-"]
            => "Usage: gobby tasks ready [OPTIONS]\nTry 'gobby tasks ready --help' for help.\n\nError: Got unexpected extra argument (-)\n";
        // capture line 112
        f3_tasks_blocked: ["tasks", "blocked", "-"]
            => "Usage: gobby tasks blocked [OPTIONS]\nTry 'gobby tasks blocked --help' for help.\n\nError: Got unexpected extra argument (-)\n";
        // capture line 113
        f3_tasks_stats: ["tasks", "stats", "-"]
            => "Usage: gobby tasks stats [OPTIONS]\nTry 'gobby tasks stats --help' for help.\n\nError: Got unexpected extra argument (-)\n";
        // capture line 114
        f4_comms_attach: ["comms", "attach", "--captionX"]
            => "Usage: gobby comms attach [OPTIONS] CHANNEL_NAME FILENAME\nTry 'gobby comms attach --help' for help.\n\nError: No such option '--captionX'. Did you mean '--caption'?\n";
    }
}

/// No close match: these rows must stay byte-identical across the fix.
mod unchanged {
    use super::check;

    rows! {
        // capture line 68
        nomatch_comms: ["comms", "--zzzzzz"]
            => "Usage: gobby comms [OPTIONS] COMMAND [ARGS]...\nTry 'gobby comms --help' for help.\n\nError: No such option '--zzzzzz'.\n";
        // capture line 70
        nomatch_cron: ["cron", "--zzzzzz"]
            => "Usage: gobby cron [OPTIONS] COMMAND [ARGS]...\nTry 'gobby cron --help' for help.\n\nError: No such option '--zzzzzz'.\n";
        // capture line 72
        nomatch_hooks: ["hooks", "--zzzzzz"]
            => "Usage: gobby hooks [OPTIONS] COMMAND [ARGS]...\nTry 'gobby hooks --help' for help.\n\nError: No such option '--zzzzzz'.\n";
        // capture line 74
        nomatch_mcp_proxy: ["mcp-proxy", "--zzzzzz"]
            => "Usage: gobby mcp-proxy [OPTIONS] COMMAND [ARGS]...\nTry 'gobby mcp-proxy --help' for help.\n\nError: No such option '--zzzzzz'.\n";
        // capture line 76
        nomatch_memory: ["memory", "--zzzzzz"]
            => "Usage: gobby memory [OPTIONS] COMMAND [ARGS]...\nTry 'gobby memory --help' for help.\n\nError: No such option '--zzzzzz'.\n";
        // capture line 78
        nomatch_projects: ["projects", "--zzzzzz"]
            => "Usage: gobby projects [OPTIONS] COMMAND [ARGS]...\nTry 'gobby projects --help' for help.\n\nError: No such option '--zzzzzz'.\n";
        // capture line 80
        nomatch_rules: ["rules", "--zzzzzz"]
            => "Usage: gobby rules [OPTIONS] COMMAND [ARGS]...\nTry 'gobby rules --help' for help.\n\nError: No such option '--zzzzzz'.\n";
        // capture line 82
        nomatch_sessions: ["sessions", "--zzzzzz"]
            => "Usage: gobby sessions [OPTIONS] COMMAND [ARGS]...\nTry 'gobby sessions --help' for help.\n\nError: No such option '--zzzzzz'.\n";
        // capture line 84
        nomatch_skills: ["skills", "--zzzzzz"]
            => "Usage: gobby skills [OPTIONS] COMMAND [ARGS]...\nTry 'gobby skills --help' for help.\n\nError: No such option '--zzzzzz'.\n";
        // capture line 86
        nomatch_tasks_list: ["tasks", "list", "--zzzzzz"]
            => "Usage: gobby tasks list [OPTIONS]\nTry 'gobby tasks list --help' for help.\n\nError: No such option '--zzzzzz'.\n";
        // capture line 87
        nomatch_tasks_ready: ["tasks", "ready", "--zzzzzz"]
            => "Usage: gobby tasks ready [OPTIONS]\nTry 'gobby tasks ready --help' for help.\n\nError: No such option '--zzzzzz'.\n";
        // capture line 88
        nomatch_tasks_blocked: ["tasks", "blocked", "--zzzzzz"]
            => "Usage: gobby tasks blocked [OPTIONS]\nTry 'gobby tasks blocked --help' for help.\n\nError: No such option '--zzzzzz'.\n";
        // capture line 89
        nomatch_tasks_stats: ["tasks", "stats", "--zzzzzz"]
            => "Usage: gobby tasks stats [OPTIONS]\nTry 'gobby tasks stats --help' for help.\n\nError: No such option '--zzzzzz'.\n";
        // capture line 90
        nomatch_tasks_search: ["tasks", "search", "--zzzzzz"]
            => "Usage: gobby tasks search [OPTIONS] QUERY\nTry 'gobby tasks search --help' for help.\n\nError: No such option '--zzzzzz'.\n";
        // capture line 91
        nomatch_tasks_suggest: ["tasks", "suggest", "--zzzzzz"]
            => "Usage: gobby tasks suggest [OPTIONS]\nTry 'gobby tasks suggest --help' for help.\n\nError: No such option '--zzzzzz'.\n";
        // capture line 92
        nomatch_tasks_validation_history: ["tasks", "validation-history", "--zzzzzz"]
            => "Usage: gobby tasks validation-history [OPTIONS] TASK\nTry 'gobby tasks validation-history --help' for help.\n\nError: No such option '--zzzzzz'.\n";
        // capture line 93
        nomatch_tasks_diff: ["tasks", "diff", "--zzzzzz"]
            => "Usage: gobby tasks diff [OPTIONS] TASK\nTry 'gobby tasks diff --help' for help.\n\nError: No such option '--zzzzzz'.\n";
        // capture line 94
        nomatch_tasks_doctor: ["tasks", "doctor", "--zzzzzz"]
            => "Usage: gobby tasks doctor [OPTIONS]\nTry 'gobby tasks doctor --help' for help.\n\nError: No such option '--zzzzzz'.\n";
    }
}

/// Pair 2 (RED 5485): '-' and unknown words at a group, boolean short clusters, and the hooks run
/// suggestion. Each row fails before the fix. Expected stderr is Python's, from
/// capture_pair2.jsonl (sha256 5d8f5dfd43371180bf87c7be3040a1fc3918ca67410b1ba29cb3b3bec2aa4839).
mod pair2 {
    use super::check;

    rows! {
        // pair-2 capture line 2
        dash_cron: ["cron", "-"]
            => "Usage: gobby cron [OPTIONS] COMMAND [ARGS]...\nTry 'gobby cron --help' for help.\n\nError: No such command '-'.\n";
        // pair-2 capture line 4
        dash_mcp_proxy: ["mcp-proxy", "-"]
            => "Usage: gobby mcp-proxy [OPTIONS] COMMAND [ARGS]...\nTry 'gobby mcp-proxy --help' for help.\n\nError: No such command '-'.\n";
        // pair-2 capture line 6
        dash_projects: ["projects", "-"]
            => "Usage: gobby projects [OPTIONS] COMMAND [ARGS]...\nTry 'gobby projects --help' for help.\n\nError: No such command '-'.\n";
        // pair-2 capture line 7
        dash_rules: ["rules", "-"]
            => "Usage: gobby rules [OPTIONS] COMMAND [ARGS]...\nTry 'gobby rules --help' for help.\n\nError: No such command '-'.\n";
        // pair-2 capture line 8
        dash_sessions: ["sessions", "-"]
            => "Usage: gobby sessions [OPTIONS] COMMAND [ARGS]...\nTry 'gobby sessions --help' for help.\n\nError: No such command '-'.\n";
        // pair-2 capture line 10
        dash_tasks: ["tasks", "-"]
            => "Usage: gobby tasks [OPTIONS] COMMAND [ARGS]...\nTry 'gobby tasks --help' for help.\n\nError: No such command '-'.\n";
        // pair-2 capture line 11
        unknown_tasks_command: ["tasks", "bogus"]
            => "Usage: gobby tasks [OPTIONS] COMMAND [ARGS]...\nTry 'gobby tasks --help' for help.\n\nError: No such command 'bogus'.\n";
        // gclient contract, no capture: `close` is a real Python tasks subcommand
        // (src/gobby/cli/tasks/crud.py:276) that gclient does not port. A ref is present,
        // so the refusal is about the command, not a missing argument.
        unported_tasks_command: ["tasks", "close", "1"]
            => "Usage: gobby tasks [OPTIONS] COMMAND [ARGS]...\nTry 'gobby tasks --help' for help.\n\nError: Command 'close' is not available in gclient.\n";
        // pair-2 capture line 13
        cluster_tasks_search_unknown: ["tasks", "search", "-az", "query"]
            => "Usage: gobby tasks search [OPTIONS] QUERY\nTry 'gobby tasks search --help' for help.\n\nError: No such option '-z'.\n";
        // pair-2 capture line 14
        cluster_tasks_search_valued: ["tasks", "search", "-at"]
            => "Error: Option '-t' requires an argument.\n";
        // pair-2 capture line 15
        cluster_tasks_search_limit: ["tasks", "search", "-an"]
            => "Error: Option '-n' requires an argument.\n";
        // pair-2 capture line 16
        cluster_tasks_diff_unknown: ["tasks", "diff", "-ux", "task"]
            => "Usage: gobby tasks diff [OPTIONS] TASK\nTry 'gobby tasks diff --help' for help.\n\nError: No such option '-x'.\n";
        // pair-2 capture line 17
        suggest_hooks_run: ["hooks", "run", "--dry-ru"]
            => "Usage: gobby hooks run [OPTIONS] {pre-commit|pre-push|pre-merge}\nTry 'gobby hooks run --help' for help.\n\nError: No such option '--dry-ru'. Did you mean '--dry-run'?\n";
    }
}

/// Pair 2 rows whose group already answers Click's no-such-command: they must stay
/// byte-identical across the fix.
mod pair2_unchanged {
    use super::check;

    rows! {
        // pair-2 capture line 1
        dash_comms: ["comms", "-"]
            => "Usage: gobby comms [OPTIONS] COMMAND [ARGS]...\nTry 'gobby comms --help' for help.\n\nError: No such command '-'.\n";
        // pair-2 capture line 3
        dash_hooks: ["hooks", "-"]
            => "Usage: gobby hooks [OPTIONS] COMMAND [ARGS]...\nTry 'gobby hooks --help' for help.\n\nError: No such command '-'.\n";
        // pair-2 capture line 5
        dash_memory: ["memory", "-"]
            => "Usage: gobby memory [OPTIONS] COMMAND [ARGS]...\nTry 'gobby memory --help' for help.\n\nError: No such command '-'.\n";
        // pair-2 capture line 9
        dash_skills: ["skills", "-"]
            => "Usage: gobby skills [OPTIONS] COMMAND [ARGS]...\nTry 'gobby skills --help' for help.\n\nError: No such command '-'.\n";
    }
}

/// `tasks search -at bug q` is `-a` then `-t bug`, as Click declares them
/// (src/gobby/cli/tasks/search.py:15-20 `--type/-t`, :32-37 `--all-projects/-a`, :14 QUERY).
/// Before the fix gclient refuses the cluster with "Option '-a' does not take a value."
/// (tasks_search.rs:102) and sends nothing. The cwd resolves a project, so only a parsed `-a`
/// turns the request into an all-projects search.
#[tokio::test]
async fn cluster_tasks_search_flag_then_value() {
    // Click defaults: --limit 20, --min-score 0.0 (search.py:39-49); -a sends no project.
    search_in_project(
        &["search", "-at", "bug", "q"],
        serde_json::json!({
            "query": "q",
            "task_type": "bug",
            "limit": 20,
            "min_score": 0.0,
            "all_projects": true,
        }),
    )
    .await;
}

/// Control for the row above: without `-a` the same cwd sends its project, so the fixture
/// resolves and the row above observes `-a`.
#[tokio::test]
async fn search_without_all_projects_sends_the_project() {
    search_in_project(
        &["search", "-t", "bug", "q"],
        serde_json::json!({
            "query": "q",
            "task_type": "bug",
            "limit": 20,
            "min_score": 0.0,
            "project": SEARCH_PROJECT,
        }),
    )
    .await;
}

const SEARCH_PROJECT: &str = "77ca7f5b-46b1-4ce0-ac98-e3d97afa022c";

/// Runs `tasks <arguments>` in a cwd whose `.gobby/project.json` names `SEARCH_PROJECT`, and
/// checks that exactly one search request with `body` went out and the command succeeded.
async fn search_in_project(arguments: &[&str], body: serde_json::Value) {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        "/api/mcp/gobby-tasks/tools/search_tasks",
        200,
        serde_json::json!({"success": true, "result": {"tasks": [], "count": 0, "query": "q"}}),
    );
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = tempfile::tempdir().expect("isolated working directory");
    let marker = cwd.path().join(".gobby");
    std::fs::create_dir(&marker).expect("project marker directory");
    std::fs::write(
        marker.join("project.json"),
        serde_json::json!({"id": SEARCH_PROJECT}).to_string(),
    )
    .expect("project marker");
    let arguments: Vec<String> = arguments.iter().map(ToString::to_string).collect();
    let output = tasks::run_recorded(&arguments, cwd.path(), &client).await;
    let requests = daemon.requests();
    assert_eq!(
        requests.len(),
        1,
        "expected one search request; stderr {:?}",
        output.stderr
    );
    let request = &requests[0];
    assert_eq!(
        (request.method.as_str(), request.target.as_str()),
        ("POST", "/api/mcp/gobby-tasks/tools/search_tasks"),
    );
    assert_eq!(request.body, Some(body));
    assert_eq!(output.exit, 0, "stderr {:?}", output.stderr);
}

/// Pair 3 (RED 5487): options at the `tasks` group itself, whose only option is `--help`. Each
/// row fails before the fix. Expected output is Python's, from capture_pair3.jsonl (sha256
/// 46e300e9ee36aee423447b3f030bdf1008ee2c241e5e56f5f741ec468ae70769), and the recorded golden
/// cli_v2_tasks_help for the group help.
mod pair3 {
    use super::{check, invoke};
    use crate::command::operator::cli_golden::CliGolden;

    /// The recorded `gobby tasks --help` stdout.
    fn group_help() -> String {
        CliGolden::load("cli_v2_tasks_help")
            .expect("recorded tasks help")
            .response
            .stdout
    }

    rows! {
        // pair-3 capture line 2
        group_tasks_unknown_long: ["tasks", "--bogus"]
            => "Usage: gobby tasks [OPTIONS] COMMAND [ARGS]...\nTry 'gobby tasks --help' for help.\n\nError: No such option '--bogus'.\n";
        // pair-3 capture line 3
        group_tasks_suggest_help: ["tasks", "--hlep"]
            => "Usage: gobby tasks [OPTIONS] COMMAND [ARGS]...\nTry 'gobby tasks --help' for help.\n\nError: No such option '--hlep'. Did you mean '--help'?\n";
        // pair-3 capture line 4
        group_tasks_help_value: ["tasks", "--help=1"]
            => "Error: Option '--help' does not take a value.\n";
        // pair-3 capture line 5
        group_tasks_unknown_short: ["tasks", "-x"]
            => "Usage: gobby tasks [OPTIONS] COMMAND [ARGS]...\nTry 'gobby tasks --help' for help.\n\nError: No such option '-x'.\n";
    }

    /// Capture line 1. Click's no-args path prints the full group help on stderr and exits 2;
    /// the captured stderr is byte-equal to the recorded help stdout.
    #[tokio::test]
    async fn group_tasks_bare() {
        check("group_tasks_bare", &["tasks"], &group_help()).await;
    }

    /// Golden cli_v2_tasks_help: `tasks --help` prints the group help on stdout and exits 0.
    #[tokio::test]
    async fn group_tasks_help() {
        let golden = CliGolden::load("cli_v2_tasks_help").expect("recorded tasks help");
        let argv: Vec<&str> = golden.invocation.argv.iter().map(String::as_str).collect();
        assert_eq!(argv, ["tasks", "--help"], "recorded argv");
        let output = invoke(&argv).await;
        assert_eq!(
            (output.exit, output.stdout.as_str(), output.stderr.as_str()),
            (
                golden.response.exit,
                golden.response.stdout.as_str(),
                golden.response.stderr.as_str()
            ),
            "golden cli_v2_tasks_help"
        );
    }
}
