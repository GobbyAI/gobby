//! What `gobby` answers to its own options, before any verb runs.
//!
//! The expected text is the Python command's own output (Click 8.4.2) for the same words.

use std::process::{Command, Output};
use tempfile::TempDir;

const HELP: &str = include_str!("fixtures/operator_root/help.txt");
const VERSION: &str = concat!("gobby, version ", env!("CARGO_PKG_VERSION"), "\n");

/// The client under the operator name, in a home that holds only what the cases name.
struct Gobby {
    home: TempDir,
}

impl Gobby {
    fn new() -> Self {
        let home = tempfile::tempdir().expect("temporary home");
        std::fs::copy(env!("CARGO_BIN_EXE_gclient"), program(&home)).expect("copy the client");
        std::fs::write(home.path().join("real.yaml"), "{}\n").expect("write a config file");
        std::fs::create_dir(home.path().join("folder")).expect("create a folder");
        Self { home }
    }

    fn run(&self, arguments: &[&str]) -> (i32, String, String) {
        let Output {
            status,
            stdout,
            stderr,
        } = Command::new(program(&self.home))
            .args(arguments)
            .current_dir(self.home.path())
            .env("GOBBY_HOME", self.home.path())
            .env("GOBBY_NATIVE_BIN_DIR", self.home.path().join("bin"))
            .env_remove("GOBBY_PANE_ID")
            .output()
            .expect("run the client");
        (
            status.code().expect("an exit code"),
            String::from_utf8(stdout).expect("UTF-8 output"),
            String::from_utf8(stderr).expect("UTF-8 errors"),
        )
    }
}

fn program(home: &TempDir) -> std::path::PathBuf {
    home.path()
        .join(format!("gobby{}", std::env::consts::EXE_SUFFIX))
}

fn usage(error: &str) -> String {
    format!(
        "Usage: gobby [OPTIONS] COMMAND [ARGS]...\nTry 'gobby --help' for help.\n\nError: {error}\n"
    )
}

#[test]
fn help_and_version_print_pythons_text() {
    let gobby = Gobby::new();
    // The first of the two on the line wins, and both win over the words after them and over a
    // config path that does not exist.
    for (arguments, expected) in [
        (&["--help"][..], HELP),
        (&["--help", "--version"], HELP),
        (&["--help", "nosuch"], HELP),
        (&["--config", "real.yaml", "--help"], HELP),
        (&["--config", "missing.yaml", "--help"], HELP),
        (&["--", "--help"], HELP),
        (&["--config", "real.yaml", "--", "--help"], HELP),
        (&["--version"], VERSION),
        (&["--version", "--help"], VERSION),
        (&["--version", "nosuch"], VERSION),
        (&["--config", "missing.yaml", "--version"], VERSION),
        (&["--", "--version"], VERSION),
    ] {
        assert_eq!(
            gobby.run(arguments),
            (0, expected.to_owned(), String::new()),
            "{arguments:?}"
        );
    }
}

#[test]
fn misused_root_options_match_click() {
    let gobby = Gobby::new();
    for (arguments, error) in [
        (&["--version=1"][..], "'--version' does not take a value"),
        (&["--help=1"], "'--help' does not take a value"),
        (&["--help", "--help=1"], "'--help' does not take a value"),
        (&["--config"], "'--config' requires an argument"),
        (&["--help", "--config"], "'--config' requires an argument"),
        (&["--", "--config"], "'--config' requires an argument"),
    ] {
        assert_eq!(
            gobby.run(arguments),
            (2, String::new(), format!("Error: Option {error}.\n")),
            "{arguments:?}"
        );
    }
    for (arguments, error) in [
        (&["--nosuch"][..], "No such option '--nosuch'."),
        (&["--nosuch=1"], "No such option '--nosuch'."),
        (&["--nosuch", "--help"], "No such option '--nosuch'."),
        (&["--version", "--nosuch"], "No such option '--nosuch'."),
        (&["--", "--nosuch"], "No such option '--nosuch'."),
        (
            &["--conf", "real.yaml"],
            "No such option '--conf'. Did you mean '--config'?",
        ),
        (&["--he"], "No such option '--he'. Did you mean '--help'?"),
        (
            &["--ver"],
            "No such option '--ver'. Did you mean '--version'?",
        ),
        (&["-h"], "No such option '-h'."),
        (&["-xy"], "No such option '-x'."),
        (&["-x=1"], "No such option '-x'."),
        (&["-config"], "No such option '-c'."),
        (&["--", "-x"], "No such option '-x'."),
    ] {
        assert_eq!(
            gobby.run(arguments),
            (2, String::new(), usage(error)),
            "{arguments:?}"
        );
    }
}

#[test]
fn the_config_path_must_exist_and_needs_a_command() {
    let gobby = Gobby::new();
    for (arguments, shown) in [
        (&["--config", "missing.yaml"][..], "'missing.yaml'"),
        (&["--config=missing.yaml"], "'missing.yaml'"),
        (&["--config="], "''"),
        (&["--config", "--help"], "'--help'"),
        (&["--config", "real.yaml/x"], "'real.yaml/x'"),
        (&["--config", "it's.yaml"], "\"it's.yaml\""),
        (&["--config", "tab\there.yaml"], "'tab\\there.yaml'"),
        (&["--", "--config", "missing.yaml"], "'missing.yaml'"),
        // The last one counts.
        (
            &[
                "--config",
                "real.yaml",
                "--config",
                "missing.yaml",
                "nosuch",
            ],
            "'missing.yaml'",
        ),
    ] {
        let error = format!("Invalid value for '--config': Path {shown} does not exist.");
        assert_eq!(
            gobby.run(arguments),
            (2, String::new(), usage(&error)),
            "{arguments:?}"
        );
    }
    for arguments in [
        &["--config", "real.yaml"][..],
        &["--config=real.yaml"],
        &["--config", "folder"],
        &["--config", "real.yaml", "--"],
        &["--"],
    ] {
        assert_eq!(
            gobby.run(arguments),
            (2, String::new(), usage("Missing command.")),
            "{arguments:?}"
        );
    }
}

#[test]
fn an_unknown_command_gets_clicks_suggestion() {
    let gobby = Gobby::new();
    for (arguments, error) in [
        (&["nosuch"][..], "No such command 'nosuch'."),
        (&["nosuch", "--help"], "No such command 'nosuch'."),
        (&["", "--help"], "No such command ''."),
        (&["-"], "No such command '-'."),
        (&["--", "-"], "No such command '-'."),
        (&["--", "--"], "No such command '--'."),
        (&["--", "nosuch"], "No such command 'nosuch'."),
        (
            &["--config", "real.yaml", "nosuch"],
            "No such command 'nosuch'.",
        ),
        // Click parses these words again, and then still looks for a command of that name.
        (
            &["--", "--config", "real.yaml", "nosuch"],
            "No such command '--config'.",
        ),
        (&["it's"], "No such command \"it's\"."),
        (
            &["agent"],
            "No such command 'agent'. Did you mean 'agents'?",
        ),
        (
            &["statu"],
            "No such command 'statu'. (Did you mean one of: 'restart', 'start', 'status'?)",
        ),
        (
            &["plan-s"],
            "No such command 'plan-s'. (Did you mean one of: 'panes', 'plan', 'plans'?)",
        ),
    ] {
        assert_eq!(
            gobby.run(arguments),
            (2, String::new(), usage(error)),
            "{arguments:?}"
        );
    }
}

/// A command that the help lists never answers `No such command`, and a config path is refused
/// instead of ignored while no verb reads it.
#[test]
fn a_listed_command_without_a_native_verb_says_so() {
    let gobby = Gobby::new();
    for (arguments, subject) in [
        (&["agents", "--help"][..], "agents"),
        (&["pipelines", "list"], "pipelines"),
        (&["--config", "real.yaml", "status", "--help"], "--config"),
        (&["--config", "real.yaml", "lease", "--help"], "--config"),
        (&["--config", "real.yaml", "agents"], "--config"),
    ] {
        assert_eq!(
            gobby.run(arguments),
            (
                1,
                String::new(),
                format!("Error: gobby {subject} is not ported yet.\n")
            ),
            "{arguments:?}"
        );
    }
}
