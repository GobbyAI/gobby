//! `gobby projects repair`: the checkout drift report and its `--fix` registration.

use std::path::Path;

use serde_json::{json, Value};

use super::{assert_refused, row, words, Place, MACHINE, PROJECT, ROOT};
use crate::command::operator::cli_golden::CliGolden;
use crate::command::operator::{projects, OperatorClient, OperatorOutput};
use crate::mock_daemon::MockDaemon;

const NAME: &str = "cli-v5b-plan-project";
const HELP: &str = "Usage: gobby projects repair [OPTIONS]

  Repair checkout/marker drift from the current directory.

  Without --fix, prints issues found. With --fix, registers a missing checkout
  only when the cwd marker is valid at this root.

Options:
  --fix   Apply fixes (default is dry-run)
  --help  Show this message and exit.
";

/// The root the verb reports: the checkout with its symlinks resolved, as Python's `realpath`.
fn canonical(place: &Place) -> String {
    std::fs::canonicalize(place.cwd.path())
        .expect("canonical checkout")
        .to_str()
        .expect("UTF-8 checkout")
        .to_owned()
}

/// Run repair from `cwd` against a daemon that answers the project lookup with `lookup` and the
/// registration with `register`; `None` means that request must not be sent.
async fn run_repair(
    arguments: &[&str],
    cwd: &Path,
    home: &Path,
    lookup: Option<(u16, Value)>,
    register: Option<(Value, u16, Value)>,
) -> OperatorOutput {
    let project = format!("/api/projects/{PROJECT}");
    let checkouts = format!("/api/projects/{PROJECT}/checkouts");
    let daemon = MockDaemon::start("operator").await;
    if let Some((status, reply)) = &lookup {
        daemon.enqueue("GET", &project, *status, reply.clone());
    }
    if let Some((_, status, reply)) = &register {
        daemon.enqueue("POST", &checkouts, *status, reply.clone());
    }
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let mut argv = vec!["repair"];
    argv.extend_from_slice(arguments);
    let output = projects::run(&words(&argv), cwd, home, &client).await;
    let requests = daemon.requests();
    assert_eq!(
        requests.len(),
        usize::from(lookup.is_some()) + usize::from(register.is_some()),
        "requests sent by {argv:?}"
    );
    if lookup.is_some() {
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].target, project);
    }
    if let Some((body, _, _)) = register {
        assert_eq!(requests[1].method, "POST");
        assert_eq!(requests[1].target, checkouts);
        assert_eq!(
            requests[1].authorization.as_deref(),
            Some("Bearer operator")
        );
        assert_eq!(requests[1].body, Some(body));
    }
    output
}

async fn repair_at(
    place: &Place,
    arguments: &[&str],
    lookup: Option<(u16, Value)>,
    register: Option<(Value, u16, Value)>,
) -> OperatorOutput {
    run_repair(
        arguments,
        place.cwd.path(),
        place.home.path(),
        lookup,
        register,
    )
    .await
}

fn found(root: Option<&str>) -> Option<(u16, Value)> {
    Some((200, row(PROJECT, NAME, root)))
}

#[tokio::test]
async fn repair_matches_recorded_cli_for_a_missing_checkout() {
    let golden = CliGolden::load("cli_v5b_projects_repair").expect("recorded repair case");
    assert_eq!(golden.invocation.argv, words(&["projects", "repair"]));
    let place = Place::new();
    let output = repair_at(&place, &[], found(None), None).await;
    golden.assert_output(
        output.exit,
        &output.stdout.replace(
            &canonical(&place),
            "@root:home@/plan/cli_v5b_projects_repair",
        ),
        &output.stderr,
    );
}

#[tokio::test]
async fn repair_matches_recorded_cli_outside_a_project() {
    let golden =
        CliGolden::load("cli_v5b_projects_repair_outside_project").expect("recorded repair case");
    assert_eq!(golden.invocation.argv, words(&["projects", "repair"]));
    let place = Place::new();
    std::fs::remove_dir_all(place.cwd.path().join(".gobby")).expect("remove the marker");
    let output = repair_at(&place, &[], None, None).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
}

#[tokio::test]
async fn fix_registers_the_missing_checkout_at_the_canonical_root() {
    let place = Place::new();
    let root = canonical(&place);
    let created = json!({"checkout": {"machine_id": MACHINE, "root_path": root}});
    let output = repair_at(
        &place,
        &["--fix"],
        found(None),
        Some((json!({"root_path": root}), 201, created)),
    )
    .await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!("Created local checkout for {NAME} at {root}.\n")
    );
    assert_eq!(output.stderr, "");
}

#[tokio::test]
async fn a_registered_checkout_at_this_root_reports_no_drift() {
    let place = Place::new();
    let root = canonical(&place);
    for arguments in [&[][..], &["--fix"][..]] {
        let output = repair_at(&place, arguments, found(Some(&root)), None).await;
        assert_eq!(output.exit, 0, "{}", output.stderr);
        assert_eq!(output.stdout, "No drift.\n");
        assert_eq!(output.stderr, "");
    }
}

#[tokio::test]
async fn a_checkout_elsewhere_points_at_rebind_without_a_write() {
    let place = Place::new();
    let root = canonical(&place);
    for arguments in [&[][..], &["--fix"][..]] {
        let output = repair_at(&place, arguments, found(Some(ROOT)), None).await;
        assert_refused(
            &output,
            &format!(
                "Local checkout is {ROOT}; cwd is {root}. \
                 Use `gobby projects rebind {NAME} {root}`.\n"
            ),
        );
    }
}

#[tokio::test]
async fn an_unknown_project_points_at_init() {
    let place = Place::new();
    let missing = json!({"detail": "Project not found"});
    let output = repair_at(&place, &["--fix"], Some((404, missing)), None).await;
    assert_eq!(output.exit, 1);
    assert_eq!(
        output.stdout,
        "The project may have been deleted. Run 'gobby init' to re-register.\n"
    );
    assert_eq!(
        output.stderr,
        format!("Project {PROJECT} not found in database.\n")
    );
}

#[tokio::test]
async fn a_refused_registration_reports_the_daemon_and_no_success() {
    let place = Place::new();
    let root = canonical(&place);
    let conflict = json!({"detail": {
        "error": "CheckoutRootTakenError",
        "message": format!("root {root} is already owned on machine {MACHINE}")
    }});
    let output = repair_at(
        &place,
        &["--fix"],
        found(None),
        Some((json!({"root_path": root}), 409, conflict)),
    )
    .await;
    assert_refused(
        &output,
        &format!("root {root} is already owned on machine {MACHINE}\n"),
    );
}

#[tokio::test]
async fn a_server_error_is_described_by_its_status_alone() {
    let place = Place::new();
    let root = canonical(&place);
    let backend = json!({"detail": {"error": "synthetic", "message": "synthetic backend text"}});
    for (status, stderr) in [
        (500, "daemon returned HTTP 500\n"),
        (503, "daemon backend unavailable (HTTP 503)\n"),
    ] {
        let output = repair_at(&place, &["--fix"], Some((status, backend.clone())), None).await;
        assert_refused(&output, stderr);
        let output = repair_at(
            &place,
            &["--fix"],
            found(None),
            Some((json!({"root_path": root}), status, backend.clone())),
        )
        .await;
        assert_refused(&output, stderr);
    }
}

/// A checkout whose project.json holds `marker`.
fn marked(marker: &str) -> Place {
    let place = Place::new();
    std::fs::write(place.cwd.path().join(".gobby/project.json"), marker).expect("project marker");
    place
}

#[tokio::test]
async fn marker_and_machine_problems_are_refused_without_a_request() {
    let sentinel = "00000000-0000-0000-0000-000000000000";
    let missing_id = "project.json missing 'id' field.\n".to_owned();
    for (marker, stderr) in [
        (json!({"name": "no-id"}).to_string(), missing_id.clone()),
        (json!({"id": ""}).to_string(), missing_id),
        (
            json!({"id": sentinel}).to_string(),
            format!("checkout-free sentinel project {sentinel} cannot own a checkout\n"),
        ),
        // Other spellings of a sentinel are refused in its canonical form, before any request.
        (
            json!({"id": sentinel.replace('-', "")}).to_string(),
            format!("checkout-free sentinel project {sentinel} cannot own a checkout\n"),
        ),
        (
            json!({"id": format!("{{{sentinel}}}")}).to_string(),
            format!("checkout-free sentinel project {sentinel} cannot own a checkout\n"),
        ),
    ] {
        let output = repair_at(&marked(&marker), &["--fix"], None, None).await;
        assert_refused(&output, &stderr);
    }

    let output = repair_at(&marked("{not json"), &[], None, None).await;
    assert_eq!(output.exit, 1);
    assert_eq!(output.stdout, "");
    assert!(
        output.stderr.starts_with("Failed to read project.json: "),
        "{}",
        output.stderr
    );

    let place = Place::new();
    std::fs::remove_file(place.home.path().join("machine_id")).expect("remove the machine ID");
    let output = repair_at(&place, &[], None, None).await;
    assert_refused(&output, "Local machine ID is unavailable\n");
}

#[tokio::test]
async fn repair_usage_matches_python_without_a_request() {
    let place = Place::new();
    let output = repair_at(&place, &["--help"], None, None).await;
    assert_eq!(output.exit, 0);
    assert_eq!(output.stdout, HELP);
    assert_eq!(output.stderr, "");

    let usage = "Usage: gobby projects repair [OPTIONS]\n\
                 Try 'gobby projects repair --help' for help.\n\n";
    for (arguments, message) in [
        (
            &["extra"][..],
            "Error: Got unexpected extra argument (extra)\n",
        ),
        (&["--bogus"][..], "Error: No such option '--bogus'.\n"),
    ] {
        let output = repair_at(&place, arguments, None, None).await;
        assert_eq!(output.exit, 2);
        assert_eq!(output.stdout, "");
        assert_eq!(output.stderr, format!("{usage}{message}"));
    }
}
