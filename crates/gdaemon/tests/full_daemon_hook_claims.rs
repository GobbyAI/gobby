//! The Python hooks over native task claims: a full daemon runs its Python worker, the seat's
//! claim and release are written by gobby-tasks instead of the Python HTTP routes, and the hook
//! route must answer and project session variables as it does over Python's own writes. The two
//! stop rows replay recorded cases; the claim row compares a natively claimed seat with a
//! Python-claimed one. Each of those tests fails when `DATABASE_URL` is unset.
//!
//! The daemon runs the explicit-Proxy configuration (`front_door.routes.hooks: proxy`), because
//! these rows are about the Python hook route, not the compiled Native default.
//!
//! The rows over the assembled candidates (#27008, order 5253) claim with a `claim_task` call into
//! the dormant native Tasks assembly (#27002), bound to a start context over the daemon's
//! database, as the verified session the gateway would hand it. The HTTP transport and its
//! admission belong to the gateway and are not exercised here. These rows fail without the hub.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
    PublishRefused, config_channel,
};
use gobby_core::grant::{AGENT_RUN_HEADER, SESSION_HEADER, TARGET_PROJECT_HEADER};
use gobby_core::mcp::{ToolCaller, ToolContext, ToolRegistry};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use gobby_daemon::task_candidates::{bind_task_candidates, task_write_fragments};
use gobby_tasks::mcp::{compose, read_fragments};
use gobby_tasks::write::claims::{Claim, ClaimMode, ClaimPath, claim_task, release_task_claim};
use gobby_test_support::corpus_v2::apply_masks;
use gobby_test_support::credentials::{
    AgentTokenClaims, mint_agent_token, write_capability_signing_key,
};
use gobby_test_support::full_daemon::{FullDaemon, SeedContext, required_test_hub_url};
use gobby_test_support::http_sender::{Credentials, agent, send_case};
use serde_json::{Value, json};
use uuid::Uuid;

use super::full_daemon::python_seed;

const GDAEMON: &str = env!("CARGO_BIN_EXE_gdaemon");
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
const MACHINE_ID: &str = "21000000-0000-4000-8000-000000000002";
/// The daemon's capability signing key, placed before start so Python reads it, not mints one.
const SIGNING_KEY: [u8; 32] = *b"hook-claims-seat-token-sign-key!";
/// The file in the daemon home that hands the run database URL from the seed to the test.
const DSN_FILE: &str = "hook-claims-test-dsn";
const SEED_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

/// Pins `front_door.routes.hooks` in the run home's bootstrap to `sys.argv[2]`, and the Tasks
/// routes to Python, whose claim the native one is compared with.
const HOOKS_ROUTE: &str = r#"
import sys
from pathlib import Path

from gobby.config.bootstrap_io import update_bootstrap_yaml


def route_row(data):
    routes = data.setdefault("front_door", {}).setdefault("routes", {})
    routes.update(hooks=sys.argv[2], tasks="proxy")


update_bootstrap_yaml(Path(sys.argv[1]) / "bootstrap.yaml", route_row)
"#;

/// The `hooks` startup entry of the corpus manifest: the synthetic agents and rules.
const STARTUP_SCRIPT: &str = r#"
import json
import os
import sys
from pathlib import Path

from gobby.storage.hub.postgres import PostgresHubDatabase
from tests.contracts.recorder_v3_agents import apply_run_startup

home = Path(sys.argv[1])
manifest = json.loads(Path("tests/contracts/v3/manifest.json").read_text(encoding="utf-8"))
apply_run_startup(
    manifest["startup"]["hooks"],
    database=PostgresHubDatabase(os.environ["SEED_DATABASE_URL"]),
    home=home,
    project_root=home.parent,
    machine_id=sys.argv[2],
)
"#;

/// A case's project and principal seeds, as the recorder applies them to a running daemon.
const CASE_SCRIPT: &str = r#"
import json
import os
import sys
from pathlib import Path

from gobby.storage.hub.postgres import PostgresHubDatabase
from tests.contracts.recorder_v3_seeds import apply_case_seeds

seeded = apply_case_seeds(
    json.loads(sys.argv[2]),
    database=PostgresHubDatabase(os.environ["SEED_DATABASE_URL"]),
    run_root=Path(sys.argv[1]).parent,
    run_token="0a1b2c3d",
)
seat = seeded.principals["seat"]
print(
    json.dumps(
        {
            "project": seeded.project_id,
            "checkout": str(seeded.checkout),
            "session": seat.session_id,
            "run": seat.run_id,
        }
    )
)
"#;

/// Runs `script` on the checkout's interpreter with the daemon home as its first argument. The
/// run database URL carries a password, so it goes through the environment only.
fn run_python(
    python: &Path,
    home: &Path,
    database_url: &str,
    script: &str,
    argument: &str,
) -> Result<String, String> {
    let output = Command::new(python)
        .arg("-c")
        .arg(script)
        .arg(home)
        .arg(argument)
        .current_dir(REPO_ROOT)
        .env_clear()
        .env("SEED_DATABASE_URL", database_url)
        .env("PATH", SEED_PATH)
        .env("HOME", home)
        .env("GOBBY_HOME", home)
        .env("GOBBY_TEST_PROTECT", "1")
        .env("PYTHONPATH", Path::new(REPO_ROOT).join("src"))
        .output()
        .map_err(|error| format!("run the seed interpreter: {error}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    if output.status.success() {
        Ok(stdout)
    } else {
        Err(format!(
            "the seed exited with {}:\n{stdout}{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ))
    }
}

fn seed_hooks(context: &SeedContext<'_>) -> Result<String, String> {
    let operator_key = python_seed(context)?;
    // These rows' subject is the Python hook route, so hooks run in the explicit-Proxy
    // configuration rather than the Native compiled default.
    run_python(
        context.python,
        context.home,
        context.database_url,
        HOOKS_ROUTE,
        "proxy",
    )?;
    run_python(
        context.python,
        context.home,
        context.database_url,
        STARTUP_SCRIPT,
        MACHINE_ID,
    )?;
    write_capability_signing_key(context.home, &SIGNING_KEY)
        .and_then(|()| {
            // The URL carries a password, so the file is created owner-only.
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(context.home.join(DSN_FILE))
        })
        .and_then(|mut file| file.write_all(context.database_url.as_bytes()))
        .map_err(|error| format!("write the test's home files: {error}"))?;
    Ok(operator_key)
}

/// One seeded agent-run seat and the corpus case it sends.
struct Seat {
    case: Value,
    project: String,
    checkout: String,
    session: String,
    run: String,
}

/// The assembled candidates' publisher: these rows read stored state, not frames.
struct Accepting;

impl FramePublisher for Accepting {
    fn publish_frames(&self, _filter: &Value, _frames: Vec<String>) -> Result<(), PublishRefused> {
        Ok(())
    }
}

/// A running daemon, and a pool on its database armed with the daemon's own write fence.
struct Harness {
    daemon: FullDaemon,
    database_url: String,
    pool: Arc<Pool>,
    runtime: tokio::runtime::Runtime,
}

impl Harness {
    /// Always `Some`: a missing hub panics.
    fn start() -> Option<Self> {
        required_test_hub_url();
        let daemon = FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
            .seed(seed_hooks)
            .start()
            .expect("the full daemon starts");
        let database_url = fs::read_to_string(daemon.run_root().join("home").join(DSN_FILE))
            .expect("the seed wrote the run database URL");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a test runtime");
        let pool = runtime.block_on(async {
            let pool = Pool::build(
                &database_url,
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-hook-claims".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )
            .expect("a pool on the run database");
            let client = pool.get().await.expect("a run database client");
            let row = client
                .query_one(
                    "SELECT deployment_token, fencing_epoch FROM deployment_runtime",
                    &[],
                )
                .await
                .expect("the daemon's one deployment row");
            drop(client);
            let (token, epoch): (String, i64) = (row.get(0), row.get(1));
            Arc::new(pool.with_fence(WriteFence::new(&token, epoch)))
        });
        Some(Self {
            daemon,
            database_url,
            pool,
            runtime,
        })
    }

    /// Applies the project and principal seeds of `case` and fills in its placeholders.
    fn seat(&self, case: &Value) -> Seat {
        let printed = run_python(
            &Path::new(REPO_ROOT).join(".venv/bin/python"),
            &self.daemon.run_root().join("home"),
            &self.database_url,
            CASE_SCRIPT,
            &case.to_string(),
        )
        .expect("the case seeds apply");
        let last = printed.lines().last().expect("the seeds print the seat");
        let seeded: Value = serde_json::from_str(last).expect("the seat is JSON");
        let field = |name: &str| seeded[name].as_str().expect(name).to_owned();
        let (checkout, run) = (field("checkout"), field("run"));
        let resolved = case
            .to_string()
            .replace("@checkout@", &checkout)
            .replace("@run_id:seat@", &run);
        Seat {
            case: serde_json::from_str(&resolved).expect("the resolved case is JSON"),
            project: field("project"),
            session: field("session"),
            checkout,
            run,
        }
    }

    fn execute(&self, sql: &str) {
        self.runtime
            .block_on(async { self.pool.get().await.unwrap().batch_execute(sql).await })
            .expect("the seed SQL applies");
    }

    /// The one JSON value `sql` returns as text for `id`.
    fn read(&self, sql: &str, id: &str) -> Value {
        let text: String = self
            .runtime
            .block_on(async { self.pool.get().await.unwrap().query_one(sql, &[&id]).await })
            .expect("the state query answers")
            .get(0);
        serde_json::from_str(&text).expect("the state is JSON")
    }

    fn variables(&self, seat: &Seat) -> Value {
        self.read(
            "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid",
            &seat.session,
        )
    }

    fn claim_natively(&self, seat: &Seat, task_id: &str) {
        let claim = Claim {
            task_id,
            session_id: &seat.session,
            mode: ClaimMode::Guarded,
            path: ClaimPath::Http,
            handed: false,
        };
        self.runtime
            .block_on(claim_task(&self.pool, &claim))
            .expect("the native claim commits");
    }

    /// Claims through Python's HTTP route with the operator key, as the recordings do.
    fn claim_through_python(&self, seat: &Seat, task_id: &str) {
        let mut case = json!({
            "name": "python_claim",
            "credential": "operator",
            "request": {
                "method": "POST",
                "path": format!("/api/tasks/{task_id}/claim"),
                "query": {},
                "headers": {},
                "body": {"session_id": seat.session},
            },
        });
        case["request"]["headers"][TARGET_PROJECT_HEADER] = json!(seat.project);
        let credentials = Credentials {
            operator_key: Some(self.daemon.operator_key().to_owned()),
            ..Credentials::default()
        };
        let captured = send_case(&agent(), &self.daemon.front_door(), &case, &credentials)
            .expect("the claim route answers");
        assert_eq!(captured["response"]["status"], 200, "{captured}");
        // Both HTTP routes send an assignment notice after the claim commits. The native leg
        // writes the claim alone, so the notice is checked and removed before the hook.
        let notices = self.read(
            "WITH removed AS (
                 DELETE FROM inter_session_messages WHERE to_session = $1::text::uuid
                 RETURNING message_type
             )
             SELECT COALESCE(json_agg(message_type), '[]')::text FROM removed",
            &seat.session,
        );
        assert_eq!(notices, json!(["task_assignment"]));
    }

    /// The dormant native Tasks assembly over the daemon's database, its seams bound to a start
    /// context as the daemon binds them: session activity over that database, an accepting
    /// publisher and the unpublished configuration.
    fn assembled(&self) -> ToolRegistry {
        let mut services = Extensions::new();
        let machine = Uuid::parse_str(MACHINE_ID).expect("the machine id");
        let mut fragments = task_write_fragments(Arc::clone(&self.pool), machine, &mut services);
        fragments.extend(read_fragments(Arc::clone(&self.pool)));
        let registry = ToolRegistry::new(compose(fragments)).expect("the assembly composes");
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let context = FamilyContext::new(ContextParts {
            publisher: Arc::new(Accepting),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::clone(&self.pool)),
            config,
            home: PathBuf::new(),
            degraded: DegradedServices::default(),
            config_publisher,
            startup: None,
            extensions: services,
        });
        let _runtime = self.runtime.enter();
        bind_task_candidates(&context);
        registry
    }

    /// The seat's verified session, as the daemon hands it to a dispatched tool.
    fn caller(seat: &Seat) -> ToolContext {
        ToolContext {
            session_id: Some(seat.session.clone()),
            project_id: Some(seat.project.clone()),
            machine_id: Some(MACHINE_ID.to_owned()),
            caller: Some(ToolCaller::Session {
                session_id: seat.session.clone(),
                project_id: seat.project.clone(),
                user_id: None,
            }),
            ..Default::default()
        }
    }

    /// Claims with `claim_task` through the assembled candidates as the seat's verified session,
    /// and checks the answer and the stored claim and link before any hook runs.
    fn claim_through_assembly(&self, seat: &Seat, task_id: &str) {
        let answer = self
            .runtime
            .block_on(self.assembled().call(
                "gobby-tasks",
                "claim_task",
                Self::caller(seat),
                json!({"task_id": task_id}),
            ))
            .expect("claim_task answers");
        assert_eq!(answer["task_id"], task_id, "{answer}");
        for refused in ["error", "error_code", "already_claimed"] {
            assert!(answer.get(refused).is_none(), "{answer}");
        }
        assert_eq!(self.holder(task_id), json!(seat.session), "{answer}");
        let links = self.read(
            &format!(
                "SELECT COALESCE(json_agg(action ORDER BY action), '[]')::text
                 FROM session_tasks WHERE session_id = $1::text::uuid AND task_id = '{task_id}'"
            ),
            &seat.session,
        );
        assert_eq!(links, json!(["claimed"]), "{answer}");
    }

    /// Releases the seat's own claim with `release_task_claim` through the assembled candidates
    /// as the seat's verified session. The seat's role, the case's synthetic agent, gets a
    /// project definition: the recorded global body, rule selection included, plus
    /// `release_own_claim`, the authority the tool reads. The answer and the cleared holder are
    /// checked before any hook runs.
    fn release_through_assembly(&self, seat: &Seat, task_id: &str) {
        let role = seat.case["seed"][1]["principal"]["agent"]
            .as_str()
            .expect("the case names the seat's agent");
        let granted = self.read(
            &format!(
                r#"WITH granted AS (
                     INSERT INTO agent_definitions (id, project_id, name, definition_json, enabled)
                     SELECT gen_random_uuid(), $1::text::uuid, name,
                            definition_json || '{{"capabilities": ["release_own_claim"]}}', true
                     FROM agent_definitions WHERE project_id IS NULL AND name = '{role}'
                     RETURNING name
                 )
                 SELECT json_agg(name)::text FROM granted"#
            ),
            &seat.project,
        );
        assert_eq!(granted, json!([role]));
        let answer = self
            .runtime
            .block_on(self.assembled().call(
                "gobby-tasks",
                "release_task_claim",
                Self::caller(seat),
                json!({
                    "task_id": task_id,
                    "holder_session_ref": seat.session,
                    "reason": "the seat's work is done",
                }),
            ))
            .expect("release_task_claim answers");
        assert_eq!(answer["task_id"], task_id, "{answer}");
        assert_eq!(
            answer["released_from_session_id"],
            json!(seat.session),
            "{answer}"
        );
        assert_eq!(
            answer["released_by_session_id"],
            json!(seat.session),
            "{answer}"
        );
        assert!(answer.get("error").is_none(), "{answer}");
        assert_eq!(self.holder(task_id), Value::Null, "{answer}");
    }

    /// The task's holder, or null.
    fn holder(&self, task_id: &str) -> Value {
        self.read(
            "SELECT COALESCE(to_json(claimed_by_session_id), 'null')::text
             FROM tasks WHERE id = $1::text::uuid",
            task_id,
        )
    }

    /// Sends the seat's hook envelope with its agent-run token. The receipt id is random, so a
    /// valid one is replaced by the recordings' ordinal.
    fn send_hook(&self, seat: &Seat) -> Value {
        let elapsed = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let now = i64::try_from(elapsed.as_secs()).unwrap();
        let token = mint_agent_token(
            &SIGNING_KEY,
            &AgentTokenClaims {
                session_id: &seat.session,
                project_id: &seat.project,
                machine_id: MACHINE_ID,
                iat: now,
                exp: now + 3600,
                agent_run_id: Some(&seat.run),
                managed_execution_id: None,
                kind: Some("agent_run"),
            },
        );
        let mut case = seat.case.clone();
        case["credential"] = json!("none");
        let headers = &mut case["request"]["headers"];
        headers["Authorization"] = json!(format!("Bearer {token}"));
        headers[AGENT_RUN_HEADER] = json!(seat.run);
        headers[SESSION_HEADER] = json!(seat.session);
        headers[TARGET_PROJECT_HEADER] = json!(seat.project);
        let mut captured = send_case(
            &agent(),
            &self.daemon.front_door(),
            &case,
            &Credentials::default(),
        )
        .expect("the hook route answers");
        if let Some(receipt) =
            captured.pointer_mut("/response/body/_gobby_delivery_receipt/receipt_id")
            && receipt
                .as_str()
                .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
        {
            *receipt = json!("@uuid:1@");
        }
        captured["response"].take()
    }

    /// Sends the recorded stop and compares the answer, and the session variables around it,
    /// with the recording under its own masks.
    fn assert_recorded_stop(&self, seat: &Seat) {
        let before = self.variables(seat);
        let response = self.send_hook(seat);
        let mut recorded = seat.case.clone();
        let mut actual = recorded.clone();
        let change = &mut actual["db_delta"][0]["recorded"]["changed"][0];
        change["key"]["session_id"] = json!(seat.session);
        change["before"] = before;
        change["after"] = self.variables(seat);
        actual["response"] = response;
        let mask = recorded["mask"].clone();
        apply_masks(&mut recorded, &mask);
        apply_masks(&mut actual, &mask);
        for part in ["response", "db_delta"] {
            assert_eq!(actual[part], recorded[part], "{}: {part}", recorded["name"]);
        }
    }

    fn teardown(self) {
        drop(self.pool);
        self.daemon.teardown().expect("teardown");
    }
}

fn corpus(file: &str) -> String {
    let path = Path::new(REPO_ROOT).join("tests/contracts/v3").join(file);
    fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// The recorded case `name`, seeded up to its HTTP steps, and the id of the task they claim.
fn recorded_stop(harness: &Harness, name: &str) -> (Seat, String) {
    let case: Value = serde_json::from_str(&corpus(&format!("{name}.json"))).unwrap();
    let claim_path = case["seed"][3]["http"]["path"].as_str().unwrap();
    let task_id = claim_path
        .strip_prefix("/api/tasks/")
        .and_then(|rest| rest.strip_suffix("/claim"))
        .expect("the fourth seed step claims the task")
        .to_owned();
    let seat = harness.seat(&case);
    harness.execute(&corpus(&format!("seeds/{name}.sql")));
    (seat, task_id)
}

#[test]
fn stop_is_blocked_after_a_native_claim() {
    let Some(harness) = Harness::start() else {
        return;
    };
    let (seat, task_id) = recorded_stop(&harness, "hooks_stop_claimed_blocked");
    harness.claim_natively(&seat, &task_id);
    harness.assert_recorded_stop(&seat);
    harness.teardown();
}

#[test]
fn stop_is_allowed_after_a_native_claim_and_release() {
    let Some(harness) = Harness::start() else {
        return;
    };
    let (seat, task_id) = recorded_stop(&harness, "hooks_stop_released_allowed");
    harness.claim_natively(&seat, &task_id);
    harness
        .runtime
        .block_on(release_task_claim(&harness.pool, &task_id))
        .expect("the native release commits");
    harness.assert_recorded_stop(&seat);
    harness.teardown();
}

/// Seeds a seat named `name` with one open task, claims the task with `claim`, sends the
/// claim tool's post-tool-use envelope, and returns everything observed with the seat's own
/// ids, name and checkout replaced by labels and the selection times masked.
fn observed_claim(
    harness: &Harness,
    name: &str,
    task_id: &str,
    claim: fn(&Harness, &Seat, &str),
) -> Value {
    const RECORDED: &str = "hooks_post_tool_claim_observed";
    let case = corpus(&format!("{RECORDED}.json")).replace(RECORDED, name);
    let seat = harness.seat(&serde_json::from_str(&case).unwrap());
    harness.execute(&format!(
        "INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category,
             review_fail_count, seq_num, path_cache, labels, created_at, updated_at)
         VALUES ('{task_id}', '{}', 'Synthetic claimed task', 2, 'task', 'pending', 'code',
             0, 1, '1', '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        seat.project
    ));
    claim(harness, &seat, task_id);
    let before = harness.variables(&seat);
    let response = harness.send_hook(&seat);
    let mut observed = json!({
        "before": before,
        "response": response,
        "after": harness.variables(&seat),
        "owner": harness.read(
            "SELECT COALESCE(to_json(claimed_by_session_id), 'null')::text
             FROM tasks WHERE id = $1::text::uuid",
            task_id,
        ),
        "links": harness.read(
            "SELECT COALESCE(json_agg(action ORDER BY action), '[]')::text
             FROM session_tasks WHERE session_id = $1::text::uuid",
            &seat.session,
        ),
    });
    apply_masks(
        &mut observed,
        &json!([
            "/before/task_selection_history/0/epoch",
            "/after/task_selection_history/0/epoch",
        ]),
    );
    // The checkout path ends in the name, so it is replaced first.
    let mut text = observed.to_string();
    for (value, label) in [
        (seat.checkout.as_str(), "@checkout@"),
        (&seat.project, "@project@"),
        (&seat.session, "@session@"),
        (&seat.run, "@run@"),
        (task_id, "@task@"),
        (name, "@name@"),
    ] {
        text = text.replace(value, label);
    }
    serde_json::from_str(&text).unwrap()
}

#[test]
fn the_claim_envelope_matches_over_a_python_and_a_native_claim() {
    let Some(harness) = Harness::start() else {
        return;
    };
    let python = observed_claim(
        &harness,
        "hooks_claim_by_python",
        "c1a10000-0000-4000-8000-000000000001",
        Harness::claim_through_python,
    );
    let native = observed_claim(
        &harness,
        "hooks_claim_by_native",
        "c1a10000-0000-4000-8000-000000000002",
        Harness::claim_natively,
    );
    // The envelope reached the hooks, over a claim that was already projected.
    assert_eq!(python["before"]["task_claimed"], true, "{python}");
    assert_eq!(python["response"]["status"], 200, "{python}");
    assert_eq!(
        python["after"]["mcp_results"]["gobby-tasks"]["claim_task"]["claimed"], true,
        "{python}"
    );
    assert!(
        python["links"]
            .as_array()
            .unwrap()
            .contains(&json!("worked_on")),
        "{python}"
    );
    assert_eq!(native, python);
    harness.teardown();
}

/// The harness for the rows over the assembled candidates, which fail without the hub.
fn hub_harness() -> Harness {
    Harness::start().expect("the rows over the assembled candidates need the isolated hub")
}

#[test]
fn stop_is_blocked_after_a_claim_through_the_assembled_candidates() {
    let harness = hub_harness();
    let (seat, task_id) = recorded_stop(&harness, "hooks_stop_claimed_blocked");
    harness.claim_through_assembly(&seat, &task_id);
    harness.assert_recorded_stop(&seat);
    harness.teardown();
}

/// The claim and its release are both the assembled tools', called as the seat.
#[test]
fn stop_is_allowed_after_a_claim_through_the_assembled_candidates_and_release() {
    let harness = hub_harness();
    let (seat, task_id) = recorded_stop(&harness, "hooks_stop_released_allowed");
    harness.claim_through_assembly(&seat, &task_id);
    harness.release_through_assembly(&seat, &task_id);
    harness.assert_recorded_stop(&seat);
    harness.teardown();
}

#[test]
fn the_claim_envelope_matches_over_a_python_and_an_assembled_claim() {
    let harness = hub_harness();
    let python = observed_claim(
        &harness,
        "hooks_claim_by_python",
        "c1a10000-0000-4000-8000-000000000003",
        Harness::claim_through_python,
    );
    let assembled = observed_claim(
        &harness,
        "hooks_claim_by_assembly",
        "c1a10000-0000-4000-8000-000000000004",
        Harness::claim_through_assembly,
    );
    assert_eq!(python["before"]["task_claimed"], true, "{python}");
    assert_eq!(python["response"]["status"], 200, "{python}");
    assert_eq!(python["owner"], "@session@", "{python}");
    assert_eq!(assembled, python);
    harness.teardown();
}
