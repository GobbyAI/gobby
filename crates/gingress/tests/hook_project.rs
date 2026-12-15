//! Hook project resolution in Python's order (`resolve_hook_project_context`), and the
//! hub's `project_checkouts` reader it uses for node events.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::Result;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::project::{GLOBAL_PROJECT_ID, PERSONAL_PROJECT_ID};
use gobby_core::route_family::BoxFut;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_ingress::cwd_marker_checkout::CwdMarker;
use gobby_ingress::project::{
    HookProjectReads, OwnedRow, ProjectError, ProjectSource, Resolution, resolve_hook_project,
};
use gobby_ingress::project_checkouts::{CheckoutRow, checkouts_for_machine};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use gobby_workflows::event::{HookEvent, HookEventType, HookLifecycle, SessionSource};
use serde_json::{Map, Value, json};
use uuid::Uuid;

const HUB: &str = "11111111-1111-4111-8111-111111111111";
const NODE: Uuid = Uuid::from_u128(0x2222_2222_2222_4222_8222_2222_2222_2222);
const NODE_TEXT: &str = "22222222-2222-4222-8222-222222222222";
const OTHER: &str = "33333333-3333-4333-8333-333333333333";
const OWNER: &str = "44444444-4444-4444-8444-444444444444";

#[derive(Default)]
struct Reads {
    sessions: HashMap<&'static str, OwnedRow>,
    cached: Option<OwnedRow>,
    active: Option<OwnedRow>,
    recovered: Option<OwnedRow>,
    rows: Option<Result<Vec<CheckoutRow>, ProjectError>>,
    context: Option<String>,
    cwd_projects: HashMap<&'static str, String>,
}

impl HookProjectReads for Reads {
    fn session<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Option<OwnedRow>> {
        Box::pin(async move { self.sessions.get(session_id).cloned() })
    }
    fn cached_session<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFut<'a, Option<OwnedRow>> {
        Box::pin(async move { self.cached.clone() })
    }
    fn active_session<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFut<'a, Option<OwnedRow>> {
        Box::pin(async move { self.active.clone() })
    }
    fn recover_session<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFut<'a, Option<OwnedRow>> {
        Box::pin(async move { self.recovered.clone() })
    }
    fn checkout_rows(&self, machine: Uuid) -> BoxFut<'_, Result<Vec<CheckoutRow>, ProjectError>> {
        Box::pin(async move {
            if machine != NODE {
                return Err(ProjectError::ReadUnavailable(format!(
                    "rows read for {machine}"
                )));
            }
            self.rows.clone().unwrap_or(Ok(Vec::new()))
        })
    }
    fn current_context(&self) -> Option<String> {
        self.context.clone()
    }
    fn cwd_project(&self, cwd: &str) -> Result<CwdMarker, ProjectError> {
        self.cwd_projects
            .get(cwd)
            .map(|id| marker(id, cwd))
            .ok_or_else(|| ProjectError::NoProjectJson(cwd.to_owned()))
    }
}

fn row(project: &str, machine: &str) -> OwnedRow {
    OwnedRow {
        project_id: Some(project.to_owned()),
        machine_id: Some(machine.to_owned()),
    }
}

fn checkout(project: &str, root: &str) -> CheckoutRow {
    CheckoutRow {
        project_id: project.to_owned(),
        root_path: root.to_owned(),
    }
}

fn event(cwd: Option<&str>, data: Value) -> HookEvent {
    let data = match data {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    HookEvent {
        event_type: HookEventType::BeforeTool,
        session_id: "cli-session".into(),
        source: SessionSource::Claude,
        timestamp: time::OffsetDateTime::UNIX_EPOCH,
        data,
        machine_id: Some(HUB.into()),
        cwd: cwd.map(str::to_owned),
        user_id: None,
        project_id: None,
        task_id: None,
        workflow_id: None,
        metadata: Map::new(),
        lifecycle: HookLifecycle::default(),
    }
}

fn marker(id: &str, root: &str) -> CwdMarker {
    CwdMarker {
        id: id.to_owned(),
        root: root.to_owned(),
        name: None,
    }
}

fn found(id: &str, source: ProjectSource) -> Result<Resolution, ProjectError> {
    Ok(Resolution::Project {
        id: id.to_owned(),
        source,
        marker: None,
    })
}

/// The resolution, then the project on both event surfaces.
type Seen = (
    Result<Resolution, ProjectError>,
    Option<String>,
    Option<Value>,
);

fn resolve(event: &mut HookEvent, scope: EpochScope, reads: &Reads) -> Result<Seen> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let resolution = runtime.block_on(resolve_hook_project(event, scope, HUB, reads));
    Ok((
        resolution,
        event.project_id.clone(),
        event.data.get("project_id").cloned(),
    ))
}

fn applied(id: &str, source: ProjectSource) -> Seen {
    (found(id, source), Some(id.to_owned()), Some(json!(id)))
}

// Step 1: an explicit project at hub origin wins before any session read.
#[test]
fn step1_hub_explicit_project_wins_and_is_applied() -> Result<()> {
    let mut event = event(Some("/srv/app"), json!({"project_id": "p-explicit"}));
    let reads = Reads {
        cached: Some(row("p-cached", HUB)),
        ..Reads::default()
    };
    let seen = resolve(&mut event, EpochScope::Local, &reads)?;
    assert_eq!(seen, applied("p-explicit", ProjectSource::Explicit));
    Ok(())
}

// Trust boundary: a node's payload project is dropped and its checkout rows decide.
#[test]
fn node_payload_project_cannot_choose_the_project() -> Result<()> {
    let mut event = event(Some("/srv/app"), json!({"project_id": "p-payload"}));
    event.project_id = Some("p-payload".into());
    let reads = Reads {
        rows: Some(Ok(vec![checkout("p-row", "/srv/app")])),
        ..Reads::default()
    };
    let seen = resolve(&mut event, EpochScope::Remote(NODE), &reads)?;
    assert_eq!(seen, applied("p-row", ProjectSource::Cwd));
    Ok(())
}

// Step 2: the platform session id is read before the terminal context's.
#[test]
fn step2_platform_session_precedes_terminal_context() -> Result<()> {
    let mut event = event(
        Some("/srv/app"),
        json!({"terminal_context": {"gobby_session_id": "s-terminal"}}),
    );
    event
        .metadata
        .insert("_platform_session_id".into(), json!("s-platform"));
    let reads = Reads {
        sessions: HashMap::from([
            ("s-platform", row("p-platform", HUB)),
            ("s-terminal", row("p-terminal", HUB)),
        ]),
        ..Reads::default()
    };
    let seen = resolve(&mut event, EpochScope::Local, &reads)?;
    assert_eq!(seen, applied("p-platform", ProjectSource::PlatformSession));
    Ok(())
}

// Step 2: a row of another machine is never bound; the next candidate is read.
#[test]
fn step2_foreign_machine_row_is_not_bound() -> Result<()> {
    let mut event = event(
        Some("/srv/app"),
        json!({"terminal_context": {"gobby_session_id": "s-terminal"}}),
    );
    event
        .metadata
        .insert("_platform_session_id".into(), json!("s-platform"));
    let reads = Reads {
        sessions: HashMap::from([
            ("s-platform", row("p-foreign", OTHER)),
            ("s-terminal", row("p-terminal", HUB)),
        ]),
        ..Reads::default()
    };
    let seen = resolve(&mut event, EpochScope::Local, &reads)?;
    assert_eq!(seen, applied("p-terminal", ProjectSource::TerminalContext));
    Ok(())
}

// Step 3: the cached row is read before the active and recovered lookups.
#[test]
fn step3_cached_session_precedes_lookups() -> Result<()> {
    let mut event = event(Some("/srv/app"), json!({}));
    let reads = Reads {
        cached: Some(row("p-cached", HUB)),
        active: Some(row("p-active", HUB)),
        recovered: Some(row("p-recovered", HUB)),
        ..Reads::default()
    };
    let seen = resolve(&mut event, EpochScope::Local, &reads)?;
    assert_eq!(seen, applied("p-cached", ProjectSource::ExistingSession));
    Ok(())
}

// Step 3: a foreign active row falls through to the recovered row.
#[test]
fn step3_recovered_session_after_foreign_active_row() -> Result<()> {
    let mut event = event(Some("/srv/app"), json!({}));
    let reads = Reads {
        cached: Some(row("p-cached", OTHER)),
        active: Some(row("p-active", OTHER)),
        recovered: Some(row("p-recovered", HUB)),
        ..Reads::default()
    };
    let seen = resolve(&mut event, EpochScope::Local, &reads)?;
    assert_eq!(seen, applied("p-recovered", ProjectSource::ExistingSession));
    Ok(())
}

// The admitted scope binds, never the event's machine_id field.
#[test]
fn event_machine_field_never_chooses_the_binding() -> Result<()> {
    let mut event = event(Some("/srv/app"), json!({}));
    event.machine_id = Some(HUB.into());
    let reads = Reads {
        cached: Some(row("p-hub-row", HUB)),
        recovered: Some(row("p-node-row", NODE_TEXT)),
        ..Reads::default()
    };
    let seen = resolve(&mut event, EpochScope::Remote(NODE), &reads)?;
    assert_eq!(seen, applied("p-node-row", ProjectSource::ExistingSession));
    Ok(())
}

// Step 4: a node cwd maps to the checkout row that encloses it.
#[test]
fn step4_node_cwd_maps_to_enclosing_row() -> Result<()> {
    let mut event = event(Some("/srv/app/src"), json!({}));
    let reads = Reads {
        rows: Some(Ok(vec![
            checkout("p-other", "/srv/other"),
            checkout("p-app", "/srv/app"),
        ])),
        ..Reads::default()
    };
    let seen = resolve(&mut event, EpochScope::Remote(NODE), &reads)?;
    assert_eq!(seen, applied("p-app", ProjectSource::Cwd));
    Ok(())
}

// Step 4: nested roots pick the longest; equal lengths keep the first in root order.
#[test]
fn step4_nested_roots_pick_the_longest_enclosing_root() -> Result<()> {
    let mut event = event(Some("/srv/app/vendor/lib/src"), json!({}));
    let reads = Reads {
        rows: Some(Ok(vec![
            checkout("p-app", "/srv/app"),
            checkout("p-lib", "/srv/app/vendor/lib"),
            checkout("p-lib-slash", "/srv/app/vendor/lib/"),
        ])),
        ..Reads::default()
    };
    let seen = resolve(&mut event, EpochScope::Remote(NODE), &reads)?;
    assert_eq!(seen, applied("p-lib", ProjectSource::Cwd));
    Ok(())
}

// Step 4: paths compare as normalised components, never as string prefixes.
#[test]
fn step4_paths_compare_by_normalised_components() -> Result<()> {
    let mut event = event(Some("/srv/application/./x/../src"), json!({}));
    let reads = Reads {
        rows: Some(Ok(vec![
            checkout("p-app", "/srv/app"),
            checkout("p-application", "/srv//application/"),
        ])),
        ..Reads::default()
    };
    let seen = resolve(&mut event, EpochScope::Remote(NODE), &reads)?;
    assert_eq!(seen, applied("p-application", ProjectSource::Cwd));
    Ok(())
}

// Step 4: no enclosing row fails closed with Python's no_checkout_row reason.
#[test]
fn step4_node_without_enclosing_row_fails_closed() -> Result<()> {
    let mut event = event(Some("/home/elsewhere"), json!({}));
    let reads = Reads {
        rows: Some(Ok(vec![checkout("p-app", "/srv/app")])),
        context: Some("p-context".into()),
        ..Reads::default()
    };
    let seen = resolve(&mut event, EpochScope::Remote(NODE), &reads)?;
    let error = ProjectError::NoCheckoutRow { machine: NODE };
    assert_eq!(
        (seen, error.to_string()),
        (
            (Err(error.clone()), None, None),
            format!("checkout_read_unavailable: no_checkout_row (machine {NODE_TEXT})"),
        )
    );
    Ok(())
}

// Step 4: an unusable node cwd is skipped, with no current-context fallback.
#[test]
fn step4_node_unusable_cwd_is_skipped_without_current_context() -> Result<()> {
    let mut event = event(Some("/"), json!({}));
    let reads = Reads {
        rows: Some(Ok(vec![checkout("p-root", "/")])),
        context: Some("p-context".into()),
        ..Reads::default()
    };
    let seen = resolve(&mut event, EpochScope::Remote(NODE), &reads)?;
    let skipped = Ok(Resolution::Skipped {
        reason: "unusable hook cwd: /".to_owned(),
    });
    assert_eq!(seen, (skipped, None, None));
    Ok(())
}

// Step 4: a failed checkout read fails closed.
#[test]
fn step4_failed_checkout_read_fails_closed() -> Result<()> {
    let mut event = event(Some("/srv/app"), json!({}));
    let failure = ProjectError::ReadUnavailable("pool closed".into());
    let reads = Reads {
        rows: Some(Err(failure.clone())),
        context: Some("p-context".into()),
        ..Reads::default()
    };
    let seen = resolve(&mut event, EpochScope::Remote(NODE), &reads)?;
    assert_eq!(seen, (Err(failure), None, None));
    Ok(())
}

// Step 5: a hub contract-probe cwd maps to the global project.
#[test]
fn step5_hub_contract_probe_cwd_is_global() -> Result<()> {
    let mut event = event(Some("/tmp/gobby-contract-probe-abc/work"), json!({}));
    let reads = Reads::default();
    let seen = resolve(&mut event, EpochScope::Local, &reads)?;
    assert_eq!(
        seen,
        applied(GLOBAL_PROJECT_ID, ProjectSource::ContractProbe)
    );
    Ok(())
}

// Step 5 is hub-only: a node's probe cwd still resolves through its checkout rows.
#[test]
fn step5_node_contract_probe_cwd_resolves_through_rows() -> Result<()> {
    let mut event = event(Some("/tmp/gobby-contract-probe-abc/work"), json!({}));
    let reads = Reads {
        rows: Some(Ok(vec![checkout(
            "p-probe",
            "/tmp/gobby-contract-probe-abc",
        )])),
        ..Reads::default()
    };
    let seen = resolve(&mut event, EpochScope::Remote(NODE), &reads)?;
    assert_eq!(seen, applied("p-probe", ProjectSource::Cwd));
    Ok(())
}

// Step 6: an unusable hub cwd uses the daemon's current project.
#[test]
fn step6_hub_unusable_cwd_uses_current_context() -> Result<()> {
    let mut event = event(Some("/"), json!({}));
    let reads = Reads {
        context: Some("p-context".into()),
        ..Reads::default()
    };
    let seen = resolve(&mut event, EpochScope::Local, &reads)?;
    assert_eq!(seen, applied("p-context", ProjectSource::CurrentContext));
    Ok(())
}

// Step 6: with no current project, an unusable hub cwd is skipped.
#[test]
fn step6_hub_unusable_cwd_without_context_is_skipped() -> Result<()> {
    let mut event = event(Some("/"), json!({}));
    let reads = Reads::default();
    let seen = resolve(&mut event, EpochScope::Local, &reads)?;
    let skipped = Ok(Resolution::Skipped {
        reason: "unusable hook cwd: /".to_owned(),
    });
    assert_eq!(seen, (skipped, None, None));
    Ok(())
}

// Step 7: a hub cwd resolves through its project metadata.
#[test]
fn step7_hub_cwd_resolves_through_project_metadata() -> Result<()> {
    let mut event = event(None, json!({"cwd": "/srv/app"}));
    let reads = Reads {
        cwd_projects: HashMap::from([("/srv/app", "p-json".to_owned())]),
        ..Reads::default()
    };
    let seen = resolve(&mut event, EpochScope::Local, &reads)?;
    let with_marker = Ok(Resolution::Project {
        id: "p-json".to_owned(),
        source: ProjectSource::Cwd,
        marker: Some(marker("p-json", "/srv/app")),
    });
    assert_eq!(
        seen,
        (
            with_marker,
            Some("p-json".to_owned()),
            Some(json!("p-json"))
        )
    );
    Ok(())
}

// Step 7: a hub event with no cwd is the personal project.
#[test]
fn step7_hub_without_cwd_is_personal() -> Result<()> {
    let mut event = event(None, json!({}));
    let reads = Reads::default();
    let seen = resolve(&mut event, EpochScope::Local, &reads)?;
    assert_eq!(seen, applied(PERSONAL_PROJECT_ID, ProjectSource::Cwd));
    Ok(())
}

// Step 7: a hub cwd without project metadata fails.
#[test]
fn step7_hub_cwd_without_metadata_fails() -> Result<()> {
    let mut event = event(Some("/srv/bare"), json!({}));
    let reads = Reads::default();
    let seen = resolve(&mut event, EpochScope::Local, &reads)?;
    let missing = ProjectError::NoProjectJson("/srv/bare".into());
    assert_eq!(seen, (Err(missing), None, None));
    Ok(())
}

/// A run database carrying the full schema, row-level security policies included.
fn migrated_database() -> Result<RunDatabase> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    anyhow::ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let identity = schema_identity();
    Ok(start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?)
}

fn pool(database: &RunDatabase) -> Result<Pool> {
    Ok(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-ingress-hook-project-test".to_owned(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?)
}

// The reader, as the daemon's pooled runtime role under the baseline's row-level
// security, returns one machine's rows in root order and no other machine's.
#[test]
fn project_checkouts_reader_returns_one_machines_rows_in_root_order() -> Result<()> {
    let database = migrated_database()?;
    let mut admin = connect_readwrite_without_grant(database.url())?;
    admin.batch_execute(&format!(
        "INSERT INTO users (id, email, name, password_hash) VALUES
            ('{OWNER}', 'hook-project@gobby.local', 'Hook Project', 'unused');
         INSERT INTO machines (id, owner_user_id) VALUES ('{NODE_TEXT}', '{OWNER}'),
            ('{OTHER}', '{OWNER}');
         INSERT INTO projects (id, name) VALUES
            ('aaaaaaaa-0000-4000-8000-000000000001', 'hook-project-a'),
            ('aaaaaaaa-0000-4000-8000-000000000002', 'hook-project-b'),
            ('aaaaaaaa-0000-4000-8000-000000000003', 'hook-project-other');
         INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES
            ('{NODE_TEXT}', 'aaaaaaaa-0000-4000-8000-000000000002', '/srv/b'),
            ('{NODE_TEXT}', 'aaaaaaaa-0000-4000-8000-000000000001', '/srv/a'),
            ('{OTHER}', 'aaaaaaaa-0000-4000-8000-000000000003', '/srv/0');"
    ))?;
    let pool = pool(&database)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let rows = runtime
        .block_on(checkouts_for_machine(&pool, NODE))
        .map_err(|error| error.to_string());
    assert_eq!(
        rows,
        Ok(vec![
            checkout("aaaaaaaa-0000-4000-8000-000000000001", "/srv/a"),
            checkout("aaaaaaaa-0000-4000-8000-000000000002", "/srv/b"),
        ])
    );
    Ok(())
}
