use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use tempfile::TempDir;

use super::run;
use crate::command::operator::cli_golden::CliGolden;
use crate::command::operator_dispatch::{self, OperatorContext};

/// A home whose `gdaemon` writes down its arguments and exits with `code`.
fn machine(code: i32) -> (TempDir, OperatorContext) {
    let root = tempfile::tempdir().expect("temporary Gobby home");
    let bin_dir = root.path().join("bin");
    fs::create_dir(&bin_dir).expect("bin");
    let gdaemon = bin_dir.join("gdaemon");
    fs::write(
        &gdaemon,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\nexit {code}\n",
            root.path().join("arguments").display()
        ),
    )
    .expect("gdaemon");
    fs::set_permissions(&gdaemon, fs::Permissions::from_mode(0o755)).expect("mode");
    let context = OperatorContext {
        config_path: None,
        cwd: root.path().to_path_buf(),
        gobby_home: root.path().to_path_buf(),
        bin_dir,
        search_path: None,
        session: None,
        daemon_url: None,
        cargo_target_dir: None,
    };
    (root, context)
}

fn arguments(root: &Path) -> Vec<String> {
    let arguments = fs::read_to_string(root.join("arguments")).unwrap_or_default();
    arguments.lines().map(str::to_owned).collect()
}

fn words(line: &[&str]) -> Vec<String> {
    line.iter().map(|word| (*word).to_owned()).collect()
}

/// A golden that the client answers itself, without a gdaemon.
async fn replay(name: &str) {
    let (root, context) = machine(0);
    let golden = CliGolden::load(name).expect(name);
    let output = operator_dispatch::run(&golden.invocation.argv, &context).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert!(arguments(root.path()).is_empty(), "{name}");
}

#[tokio::test]
async fn expose_goldens_replay() {
    for name in [
        "cli_v1a_datastores_expose_missing_bind",
        "cli_v1a_datastores_help",
        "cli_v1a_datastores_unknown_subcommand",
    ] {
        replay(name).await;
    }

    // gdaemon looks for the address and prints the refusal itself; `callers_are_admitted_first`
    // in gobby-daemon compares that text.
    let name = "cli_v1a_datastores_expose_no_tailscale_address";
    let (root, context) = machine(1);
    let golden = CliGolden::load(name).expect(name);
    let output = operator_dispatch::run(&golden.invocation.argv, &context).await;
    assert_eq!(output.exit, golden.response.exit);
    assert_eq!((output.stdout.as_str(), output.stderr.as_str()), ("", ""));
    let assets = root.path().join("services").display().to_string();
    assert_eq!(
        arguments(root.path()),
        [
            "datastores",
            "expose",
            "--assets",
            &assets,
            "--bind",
            "100.64.0.1",
            "--host",
            "cli-v1a.example.invalid",
        ]
    );
}

#[tokio::test]
async fn rotate_golden_replays() {
    replay("cli_v1a_datastores_rotate_password_unknown_service").await;
    for service in ["postgres", "falkordb"] {
        for exit in [0, 1, 2] {
            let (root, context) = machine(exit);
            let output = run(&words(&["rotate-password", service]), &context).await;
            assert_eq!(output.exit, exit, "{service}");
            assert_eq!((output.stdout.as_str(), output.stderr.as_str()), ("", ""));
            assert_eq!(
                arguments(root.path()),
                ["datastores", "rotate-password", service]
            );
        }
    }
}

#[tokio::test]
async fn usage_errors_match_click() {
    let group = "Usage: gobby datastores [OPTIONS] COMMAND [ARGS]...\n\
                 Try 'gobby datastores --help' for help.\n\n";
    let expose = "Usage: gobby datastores expose [OPTIONS]\n\
                  Try 'gobby datastores expose --help' for help.\n\n";
    let rotate = "Usage: gobby datastores rotate-password [OPTIONS] {postgres|falkordb}\n\
                  Try 'gobby datastores rotate-password --help' for help.\n\n";
    let (root, context) = machine(0);
    let lines: [(&[&str], &str, &str); 9] = [
        (&["--bogus"], group, "No such option '--bogus'."),
        (
            &["expose", "--bind"],
            "",
            "Option '--bind' requires an argument.",
        ),
        (
            &["expose", "--bind", "1"],
            expose,
            "Missing option '--host'.",
        ),
        (
            &["expose", "--hots", "x"],
            expose,
            "No such option '--hots'. Did you mean '--host'?",
        ),
        (
            &["expose", "--bind", "1", "--host", "a", "x"],
            expose,
            "Got unexpected extra argument (x)",
        ),
        (
            &["expose", "--help=1"],
            "",
            "Option '--help' does not take a value.",
        ),
        (
            &["rotate-password"],
            rotate,
            "Missing argument '{postgres|falkordb}'. Choose from:\n\tpostgres,\n\tfalkordb",
        ),
        (
            &["rotate-password", "postgres", "x"],
            rotate,
            "Got unexpected extra argument (x)",
        ),
        (
            &["rotate-password", "--force", "postgres"],
            rotate,
            "No such option '--force'.",
        ),
    ];
    for (line, usage, error) in lines {
        let output = run(&words(line), &context).await;
        assert_eq!((output.exit, output.stdout.as_str()), (2, ""), "{line:?}");
        assert_eq!(
            output.stderr,
            format!("{usage}Error: {error}\n"),
            "{line:?}"
        );
    }

    for (line, help) in [
        (
            ["expose", "--help"],
            "Usage: gobby datastores expose [OPTIONS]\n\n  \
             Expose managed datastores on a local Tailscale IPv4 address.\n\n\
             Options:\n  \
             --bind IPV4      [required]\n  \
             --host DNS_NAME  [required]\n  \
             --help           Show this message and exit.\n",
        ),
        (
            ["rotate-password", "--help"],
            "Usage: gobby datastores rotate-password [OPTIONS] {postgres|falkordb}\n\n  \
             Rotate a managed datastore password; never restarts or touches Docker.\n\n\
             Options:\n  \
             --help  Show this message and exit.\n",
        ),
    ] {
        let output = run(&words(&line), &context).await;
        assert_eq!((output.exit, output.stderr.as_str()), (0, ""), "{line:?}");
        assert_eq!(output.stdout, help);
    }

    // The group without a command prints its help as an error.
    let output = run(&[], &context).await;
    let help = CliGolden::load("cli_v1a_datastores_help").expect("golden");
    assert_eq!((output.exit, output.stdout.as_str()), (2, ""));
    assert_eq!(output.stderr, help.response.stdout);
    assert!(arguments(root.path()).is_empty());
}
