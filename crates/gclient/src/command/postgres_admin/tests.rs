use std::cell::Cell;
use std::path::Path;

use crate::command::operator::{cli_golden::CliGolden, OperatorOutput};
use crate::command::schema;

const POSTGRES_GOLDENS: &[&str] = &[
    "cli_v1a_postgres_repair_code_index",
    "cli_v1a_postgres_repair_code_index_unknown_option",
    "cli_v1a_postgres_scoped_roles",
    "cli_v1a_postgres_scoped_roles_unknown_option",
    "cli_v1a_postgres_force_revoke_run_not_a_uuid",
    "cli_v1a_postgres_force_revoke_run_unknown_execution",
];

const SCHEMA_GOLDENS: &[&str] = &[
    "cli_v1a_schema_apply",
    "cli_v1a_schema_apply_unknown_option",
    "cli_v1a_schema_help",
    "cli_v1a_schema_unknown_subcommand",
];

#[test]
fn goldens_replay() -> anyhow::Result<()> {
    let operator_home = tempfile::tempdir()?;
    let setup = operator_home.path().join(".gobby");
    std::fs::create_dir(&setup)?;
    std::fs::write(setup.join("bootstrap.yaml"), "mode: standalone\n")?;

    for name in POSTGRES_GOLDENS {
        let golden = CliGolden::load(name)?;
        let expected = match *name {
            "cli_v1a_postgres_repair_code_index" => vec!["postgres-admin", "repair-code-index"],
            "cli_v1a_postgres_scoped_roles" => vec!["postgres-admin", "scoped-roles"],
            "cli_v1a_postgres_force_revoke_run_unknown_execution" => vec![
                "postgres-admin",
                "force-revoke-run",
                "00000000-0000-4000-8000-0000000000a1",
            ],
            _ => Vec::new(),
        };
        let observed = Cell::new(false);
        let output = super::run_with(
            &golden.invocation.argv[1..],
            || gobby_core::activation::refusal_for_test("postgres", operator_home.path()),
            |_| panic!("the recorded argv does not require an interactive prompt"),
            |args| {
                assert_eq!(args, expected.as_slice());
                assert!(!observed.replace(true), "dispatch should run once");
                let stdout = match *name {
                    "cli_v1a_postgres_repair_code_index" => {
                        serde_json::from_str::<serde_json::Value>(&golden.response.stdout)
                            .expect("recorded repair report is JSON")
                            .to_string()
                    }
                    "cli_v1a_postgres_scoped_roles" => "[]".into(),
                    "cli_v1a_postgres_force_revoke_run_unknown_execution" => {
                        r#"{"completed":true,"revoked_count":0}"#.into()
                    }
                    _ => panic!("invalid argv reached dispatch"),
                };
                Ok(OperatorOutput {
                    stdout,
                    ..OperatorOutput::default()
                })
            },
        );
        assert_eq!(observed.get(), !expected.is_empty(), "dispatch for {name}");
        golden.assert_output(output.exit, &output.stdout, &output.stderr);
    }

    replay_schema_goldens(operator_home.path())?;
    Ok(())
}

#[test]
fn schema_refuses_before_dispatch() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let arguments = ["apply".to_owned()];
    let output = schema::run_with(
        &arguments,
        || gobby_core::activation::refusal_for_test("schema apply", home.path()),
        |_| panic!("an unmarked caller without an operator credential reached dispatch"),
    );
    assert_ne!(output.exit, 0);
    assert!(output.stdout.is_empty());
    assert!(output.stderr.contains("no readable operator credential"));
    Ok(())
}

#[test]
fn marked_seat_cannot_dispatch_schema_apply() {
    let arguments = ["apply".to_owned()];
    let output = schema::run_with(
        &arguments,
        || gobby_core::activation::refusal("schema apply", true),
        |_| panic!("a marked seat reached schema dispatch"),
    );
    assert_ne!(output.exit, 0);
    assert!(output.stdout.is_empty());
    assert!(output.stderr.contains("spawned_agent_refused"));
    assert!(output.stderr.contains("spawned agents may not"));
}

#[test]
fn force_revoke_honors_confirmation_and_release() {
    let execution = "00000000-0000-4000-8000-0000000000a1";
    let mut args = vec!["force-revoke-run".to_owned(), execution.to_owned()];
    let aborted = super::run_with(
        &args,
        || None,
        |prompt| {
            assert_eq!(
                prompt,
                format!("Force-revoke managed execution {execution}?")
            );
            Ok(false)
        },
        |_| panic!("an unconfirmed revoke reached dispatch"),
    );
    assert_eq!(aborted.exit, 0);
    assert_eq!(aborted.stdout, "Aborted.\n");

    args.push("--release".to_owned());
    let aborted_release = super::run_with(
        &args,
        || None,
        |prompt| {
            assert_eq!(
                prompt,
                format!("Release operator revocation for managed execution {execution}?")
            );
            Ok(false)
        },
        |_| panic!("an unconfirmed release reached dispatch"),
    );
    assert_eq!(aborted_release.exit, 0);
    assert_eq!(aborted_release.stdout, "Aborted.\n");

    args.push("--yes".to_owned());
    let released = super::run_with(
        &args,
        || None,
        |_| panic!("--yes should suppress the prompt"),
        |args| {
            assert_eq!(
                args,
                ["postgres-admin", "force-revoke-run", execution, "--release"]
            );
            Ok(OperatorOutput {
                stdout: r#"{"released":true}"#.into(),
                ..OperatorOutput::default()
            })
        },
    );
    assert_eq!(released.exit, 0);
    assert_eq!(
        released.stdout,
        "Released operator revocation; the run may re-handshake.\n"
    );
}

#[test]
fn pending_revocation_is_a_fixed_failure() {
    let args = [
        "force-revoke-run".to_owned(),
        "00000000-0000-4000-8000-0000000000a1".to_owned(),
        "--yes".to_owned(),
    ];
    let output = super::run_with(
        &args,
        || None,
        |_| panic!("--yes should suppress the prompt"),
        |_| {
            Ok(OperatorOutput {
                stdout: r#"{"completed":false,"revoked_count":0}"#.into(),
                ..OperatorOutput::default()
            })
        },
    );
    assert_ne!(output.exit, 0);
    assert!(output.stdout.is_empty());
    assert_eq!(
        output.stderr,
        "Error: Scoped-role revocation is pending retry; no credential material was displayed\n"
    );
}

#[test]
fn hub_failure_does_not_forward_child_diagnostics() {
    let args = ["scoped-roles".to_owned()];
    let output = super::run_with(
        &args,
        || None,
        |_| panic!("listing requires no confirmation"),
        |_| {
            Ok(OperatorOutput {
                exit: 1,
                stdout: r#"{"error":"postgres_unavailable"}"#.into(),
                stderr: "fixture-driver: fixture-user at fixture-host.invalid".into(),
            })
        },
    );
    assert_ne!(output.exit, 0);
    assert!(output.stdout.is_empty());
    assert_eq!(
        output.stderr,
        "Error: PostgreSQL administration could not connect to the hub\n"
    );
}

fn replay_schema_goldens(operator_home: &Path) -> anyhow::Result<()> {
    for name in SCHEMA_GOLDENS {
        let golden = CliGolden::load(name)?;
        let mut dispatched = Vec::new();
        let result = schema::run_with(
            &golden.invocation.argv[1..],
            || gobby_core::activation::refusal_for_test("schema apply", operator_home),
            |args| {
                dispatched.push(args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>());
                let stdout = match args {
                    ["schema", "apply"] => {
                        "schema public ready (baseline_applied=false, migrations_applied=0)\n"
                    }
                    ["schema", "version", "--json"] => r#"{"latest_version":506}"#,
                    _ => panic!("unexpected schema dispatch"),
                };
                Ok(OperatorOutput {
                    stdout: stdout.into(),
                    ..OperatorOutput::default()
                })
            },
        );
        if *name == "cli_v1a_schema_apply" {
            assert_eq!(
                dispatched,
                [vec!["schema", "apply"], vec!["schema", "version", "--json"]]
            );
        } else {
            assert!(dispatched.is_empty(), "invalid or help argv dispatched");
        }
        golden.assert_output(result.exit, &result.stdout, &result.stderr);
    }
    Ok(())
}

#[test]
fn schema_reports_a_version_only_after_apply_and_identity_succeed() {
    let arguments = ["apply".to_owned()];
    let apply_fails = schema::run_with(
        &arguments,
        || None,
        |args| {
            assert_eq!(args, ["schema", "apply"]);
            Ok(OperatorOutput {
                exit: 1,
                ..OperatorOutput::default()
            })
        },
    );
    assert_ne!(apply_fails.exit, 0);
    assert!(apply_fails.stdout.is_empty());

    let identity_fails = schema::run_with(
        &arguments,
        || None,
        |args| match args {
            ["schema", "apply"] => Ok(OperatorOutput::default()),
            ["schema", "version", "--json"] => Ok(OperatorOutput {
                exit: 1,
                ..OperatorOutput::default()
            }),
            _ => panic!("unexpected schema dispatch"),
        },
    );
    assert_ne!(identity_fails.exit, 0);
    assert!(identity_fails.stdout.is_empty());
    assert!(identity_fails.stderr.contains("apply completed"));
    assert!(identity_fails
        .stderr
        .contains("version could not be confirmed"));
}
