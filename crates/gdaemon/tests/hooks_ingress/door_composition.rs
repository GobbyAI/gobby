//! HOOK-3 C1: the door composed through production's `hook_extensions`. Hub-backed: without
//! DATABASE_URL naming the isolated test hub each test prints a skip line.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_daemon::front_door::FrontDoor;
use gobby_daemon::front_door::hook_execution::{
    AgyBrainRoot, ClaudeProjectsRoot, CodexObservationsPort, CwdMarkerCheckouts, DroidSessionsRoot,
    GrokSessionsRoot, ReceiptStore, RulePass,
};
use gobby_ingress::ThreadCredentialExchange;
use gobby_ingress::adapter_execution::AdapterExecutionPort;
use serde_json::{Value, json};

use super::{
    HUB_MACHINE_ID, Home, PEER, PROJECT_ID, REMOTE_MACHINE_ID, checkout, claude_payload, compose,
    composed_door, corpus_rows, delivery, door_over, expected, hook_post, known_key, observe,
    run_pool, scrub_session, seed_rule_hub, unkeyed_resolver,
};

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("a runtime")
}

async fn deliver(door: &FrontDoor, envelope_id: &str, body: Value) -> Value {
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    observe(
        door.handle(hook_post(envelope_id, &body, None), peer, false)
            .await,
    )
    .await
}

async fn claude_start(door: &FrontDoor, project: &str, suffix: &str) -> Value {
    deliver(
        door,
        &format!("n-1767225600000-c1-session-start-{suffix}"),
        delivery(
            "claude",
            "session-start",
            claude_payload(project, "SessionStart", json!({"source": "startup"})),
        ),
    )
    .await
}

fn pre_tool(project: &str, command: &str, tool_use_id: &str) -> Value {
    delivery(
        "claude",
        "pre-tool-use",
        claude_payload(
            project,
            "PreToolUse",
            json!({
                "tool_name": "Bash",
                "tool_input": {"command": command},
                "tool_use_id": tool_use_id,
            }),
        ),
    )
}

/// Runs `read` on a plain thread: the blocking client starts its own runtime, which a test's
/// async block cannot host.
fn off_runtime<T: Send>(read: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|scope| scope.spawn(read).join().expect("the database thread"))
}

/// Row count and the newest row id of `loop_progress` on the run database.
fn loop_progress(url: &str) -> (i64, Option<i32>) {
    off_runtime(|| {
        let mut client = connect_readwrite_without_grant(url).expect("connect the run database");
        let row = client
            .query_one("SELECT COUNT(*), MAX(id) FROM loop_progress", &[])
            .expect("read loop_progress");
        (row.get(0), row.get(1))
    })
}

/// Row 2: the composition inserts the door's owners, the PROJ-2 checkout port included, and
/// leaves the unported provider roots absent.
#[test]
fn composition_binds_the_door_owners_and_leaves_the_rest_absent() {
    // test-quality: allow UNCONDITIONAL_SKIP -- hub-backed; without the isolated test hub it prints a skip line
    let Some(run) = crate::fixture_database::ready_database() else {
        return;
    };
    let home = Home::new(Some(HUB_MACHINE_ID));
    runtime().block_on(async {
        let (_hook_door, context) = compose(&home.path, run_pool(run.url())).await;
        let present = [
            (
                "AdapterExecutionPort",
                context.extension::<AdapterExecutionPort>().is_some(),
            ),
            ("RulePass", context.extension::<RulePass>().is_some()),
            (
                "ReceiptStore",
                context.extension::<ReceiptStore>().is_some(),
            ),
            (
                "GrokSessionsRoot",
                context.extension::<GrokSessionsRoot>().is_some(),
            ),
            (
                "CodexObservationsPort",
                context.extension::<CodexObservationsPort>().is_some(),
            ),
            (
                "ClaudeProjectsRoot",
                context.extension::<ClaudeProjectsRoot>().is_some(),
            ),
            (
                "CwdMarkerCheckouts",
                context.extension::<CwdMarkerCheckouts>().is_some(),
            ),
            (
                "ThreadCredentialExchange",
                context.extension::<ThreadCredentialExchange>().is_some(),
            ),
        ];
        let missing: Vec<_> = present
            .iter()
            .filter(|(_, bound)| !bound)
            .map(|(name, _)| *name)
            .collect();
        assert!(
            missing.is_empty(),
            "the composition left owners unbound: {missing:?}"
        );
        assert!(context.extension::<DroidSessionsRoot>().is_none());
        assert!(context.extension::<AgyBrainRoot>().is_none());
    });
}

/// Row 3: the adapter port answers 503 until the final context binds it, serves once bound,
/// and answers 503 again once the owner that holds the binding is dropped.
#[test]
fn adapter_port_answers_503_until_bound_and_after_its_owner_drops() {
    // test-quality: allow UNCONDITIONAL_SKIP -- hub-backed; without the isolated test hub it prints a skip line
    let Some(run) = crate::fixture_database::ready_database() else {
        return;
    };
    seed_rule_hub(run.url());
    let home = Home::new(Some(HUB_MACHINE_ID));
    let (_checkout, project) = checkout();
    runtime().block_on(async {
        let (hook_door, context) = compose(&home.path, run_pool(run.url())).await;
        let door = door_over(&home.path, unkeyed_resolver(), Arc::clone(&context));
        let unbound = claude_start(&door, &project, "unbound").await;
        assert_eq!(
            unbound["status"],
            json!(503),
            "an unbound port answers 503: {unbound}"
        );
        {
            // The owner lives only in this block; leaving it drops the binding's strong Arc.
            let owner = hook_door;
            owner.bind(&context);
            let bound = claude_start(&door, &project, "bound").await;
            assert_eq!(bound["status"], json!(200), "a bound port serves: {bound}");
            owner.bind(&context);
            let rebound = claude_start(&door, &project, "rebound").await;
            assert_eq!(
                rebound["status"],
                json!(200),
                "a second bind changes nothing: {rebound}"
            );
        }
        let dropped = claude_start(&door, &project, "dropped").await;
        assert_eq!(
            dropped["status"],
            json!(503),
            "a dropped owner unbinds the port: {dropped}"
        );
    });
}

/// Row 6: shutdown drains the allow audit of a pass that allowed, within its bound.
#[test]
fn shutdown_drains_the_allow_audit_within_its_bound() {
    // test-quality: allow UNCONDITIONAL_SKIP -- hub-backed; without the isolated test hub it prints a skip line
    let Some(run) = crate::fixture_database::ready_database() else {
        return;
    };
    seed_rule_hub(run.url());
    let home = Home::new(Some(HUB_MACHINE_ID));
    let (_checkout, project) = checkout();
    runtime().block_on(async {
        let (door, hook_door, _context) =
            composed_door(&home.path, unkeyed_resolver(), run_pool(run.url())).await;
        assert_eq!(
            claude_start(&door, &project, "audit").await["status"].clone(),
            json!(200)
        );
        // A pass that evaluates no rule writes no audit line (pass.rs rule_applies), so the
        // allowed pass is a prompt the seeded context rule evaluates and applies.
        let allowed = deliver(
            &door,
            "n-1767225600000-c1-allowed-prompt",
            delivery(
                "claude",
                "user-prompt-submit",
                claude_payload(
                    &project,
                    "UserPromptSubmit",
                    json!({"prompt": "Summarise the open tasks in this project."}),
                ),
            ),
        )
        .await;
        assert_eq!(
            allowed["status"],
            json!(200),
            "the allowed call is served: {allowed}"
        );
        let counts = tokio::time::timeout(
            Duration::from_secs(10),
            hook_door.shutdown(Duration::from_secs(5)),
        )
        .await
        .expect("shutdown returns within its bound");
        assert!(
            counts.submitted >= 1,
            "the allowed pass's audit line drained: {counts:?}"
        );
    });
}

/// Row 10 (PROJ-2's door proof): a delivery whose cwd holds a `.gobby/project.json` marker
/// registers its checkout through the port the composition binds, and is served. Before the
/// port is bound the door answers 503 "no checkout registration port is bound"
/// (hook_execution.rs:464-467).
#[test]
fn a_marker_cwd_is_registered_and_served_once_the_checkout_port_is_bound() {
    // test-quality: allow UNCONDITIONAL_SKIP -- hub-backed; without the isolated test hub it prints a skip line
    let Some(run) = crate::fixture_database::ready_database() else {
        return;
    };
    seed_rule_hub(run.url());
    let home = Home::new(Some(HUB_MACHINE_ID));
    let (_checkout, project) = checkout();
    let projects = || {
        let mut client =
            connect_readwrite_without_grant(run.url()).expect("connect the run database");
        let row = client
            .query_one(
                "SELECT COUNT(*) FROM projects WHERE id = $1::text::uuid",
                &[&PROJECT_ID],
            )
            .expect("read projects");
        row.get::<_, i64>(0)
    };
    assert_eq!(projects(), 0, "the hub starts without the marker's project");
    runtime().block_on(async {
        let (door, _hook_door, _context) =
            composed_door(&home.path, unkeyed_resolver(), run_pool(run.url())).await;
        let started = claude_start(&door, &project, "marker").await;
        assert_eq!(
            started["status"],
            json!(200),
            "the marker cwd is served: {started}"
        );
    });
    assert_eq!(projects(), 1, "the marker's checkout was registered");
}

/// A project no fixture checkout or marker names.
const FOREIGN_PROJECT: &str = "7e1f2a3b-4c5d-4e6f-8a7b-9c0d1e2f3a4b";

/// Rows in `projects` with `id` on the run database.
fn project_rows(url: &str, id: &str) -> i64 {
    off_runtime(|| {
        let mut client = connect_readwrite_without_grant(url).expect("connect the run database");
        client
            .query_one(
                "SELECT COUNT(*) FROM projects WHERE id = $1::text::uuid",
                &[&id],
            )
            .expect("read projects")
            .get(0)
    })
}

/// Rows in `sessions` bound to project `id` on the run database.
fn session_rows(url: &str, id: &str) -> i64 {
    off_runtime(|| {
        let mut client = connect_readwrite_without_grant(url).expect("connect the run database");
        client
            .query_one(
                "SELECT COUNT(*) FROM sessions WHERE project_id = $1::text::uuid",
                &[&id],
            )
            .expect("read sessions")
            .get(0)
    })
}

/// Inserts a `projects` row for `id`, so a delivery naming it could be served under it.
fn seed_project(url: &str, id: &str) {
    off_runtime(|| {
        let mut client = connect_readwrite_without_grant(url).expect("connect the run database");
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'c1-fixture-' || $1)",
                &[&id],
            )
            .expect("seed the project");
    });
}

/// Row 7/8 (a), lead ruling 0b420072: a node's claimed project is untrusted. A node start sent
/// with an API key carries no CLI claimant, so the CLI claim refuses it before any project read
/// (cli_claim.rs:186-196 = session_claimant.py:325), and an agent-run header beside the key is
/// refused at admission (admission/mod.rs:407-417 = auth_service.py:332). The foreign project
/// exists, yet it is neither named nor written. The drop of a node's claimed project below
/// admission is `hook_execution::a_nodes_explicit_project_is_still_dropped`.
#[test]
fn a_node_start_with_an_api_key_is_refused_before_its_project_claim() {
    // test-quality: allow UNCONDITIONAL_SKIP -- hub-backed; without the isolated test hub it prints a skip line
    let Some(run) = crate::fixture_database::ready_database() else {
        return;
    };
    seed_rule_hub(run.url());
    seed_project(run.url(), FOREIGN_PROJECT);
    let home = Home::new(Some(HUB_MACHINE_ID));
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let mut payload = claude_payload(
        "/synthetic/node/checkout",
        "SessionStart",
        json!({
            "source": "startup",
            "project_id": FOREIGN_PROJECT,
        }),
    );
    payload["machine_id"] = json!(REMOTE_MACHINE_ID);
    let request = hook_post(
        "n-1767225600000-c1-node-foreign-claim",
        &delivery("claude", "session-start", payload),
        Some(&known_key()),
    );
    let answer = runtime().block_on(async {
        let (door, _hook_door, _context) =
            composed_door(&home.path, unkeyed_resolver(), run_pool(run.url())).await;
        observe(door.handle(request, peer, false).await).await
    });
    let text = answer.to_string();
    assert_eq!(
        answer["status"],
        json!(403),
        "the claim refuses it: {answer}"
    );
    assert!(
        text.contains("claimant_unverified"),
        "the CLI claim refused it before any project read: {answer}"
    );
    assert!(
        !text.contains(FOREIGN_PROJECT),
        "the answer names no foreign project: {answer}"
    );
    assert_eq!(
        session_rows(run.url(), FOREIGN_PROJECT),
        0,
        "no session was written under the foreign project"
    );
}

/// Row 7/8 (b) and (c), lead ruling 0b420072. (b) Control: a loopback Operator delivery that
/// names its own project is served. (c) Today a local delivery's explicit `project_id` is
/// trusted as Python trusts it (gingress project.rs:124-129; Python project_context.py:134-145,
/// and auth_service.py:136 admits an agent token to the hook route without a project check):
/// it is served under the named project, and the cwd's marker is never consulted, so the
/// marker's project is not registered. Caller confinement here is owed post-flip hardening
/// (record.md:9489, carried by TERM-HOST #26036), and that build flips this named assertion.
#[test]
fn a_local_explicit_project_is_trusted_as_python_trusts_it() {
    // test-quality: allow UNCONDITIONAL_SKIP -- hub-backed; without the isolated test hub it prints a skip line
    let Some(run) = crate::fixture_database::ready_database() else {
        return;
    };
    seed_rule_hub(run.url());
    seed_project(run.url(), FOREIGN_PROJECT);
    let home = Home::new(Some(HUB_MACHINE_ID));
    let (_checkout, project) = checkout();
    let start = |session: &str, project_id: &str| {
        delivery(
            "claude",
            "session-start",
            claude_payload(
                &project,
                "SessionStart",
                json!({
                    "source": "startup",
                    "session_id": session,
                    "project_id": project_id,
                }),
            ),
        )
    };
    runtime().block_on(async {
        let (door, _hook_door, _context) =
            composed_door(&home.path, unkeyed_resolver(), run_pool(run.url())).await;
        let trusted = deliver(
            &door,
            "n-1767225600000-c1-local-explicit-foreign",
            start("c1-explicit-foreign-session", FOREIGN_PROJECT),
        )
        .await;
        assert_eq!(
            trusted["status"],
            json!(200),
            "(c) the explicit project is served: {trusted}"
        );
        assert_eq!(
            project_rows(run.url(), PROJECT_ID),
            0,
            "(c) the explicit project is trusted; the cwd marker is not consulted"
        );
        seed_project(run.url(), PROJECT_ID);
        let own = deliver(
            &door,
            "n-1767225600000-c1-local-explicit-own",
            start("c1-explicit-own-session", PROJECT_ID),
        )
        .await;
        assert_eq!(
            own["status"],
            json!(200),
            "(b) the Operator's own project is served: {own}"
        );
    });
}

/// Row 11, parts (1) and (2): a rule-refused BeforeTool is answered with the refusal and
/// writes no `loop_progress` row. The first refusal of the turn carries the full reason and
/// each identical repeat the collapsed one (evaluation.py:395-406). The refusal is decided by
/// the rule pass before any tool handler runs (gingress pipeline/ordering.rs:564, :606-607),
/// so the stagnation clock is not reset by a refusal loop. Part (3), the allowed control's
/// TOOL_STARTED row, waits for the door's progress writer. Until that writer binds (#26890),
/// no door path writes a `loop_progress` row at all, so the unchanged-count assertion is
/// vacuous: it starts to discriminate only once an allowed call writes one.
#[test]
fn a_rule_refused_tool_call_writes_no_progress_row() {
    // test-quality: allow UNCONDITIONAL_SKIP -- hub-backed; without the isolated test hub it prints a skip line
    let Some(run) = crate::fixture_database::ready_database() else {
        return;
    };
    seed_rule_hub(run.url());
    let home = Home::new(Some(HUB_MACHINE_ID));
    let (_checkout, project) = checkout();
    runtime().block_on(async {
        let (door, _hook_door, _context) =
            composed_door(&home.path, unkeyed_resolver(), run_pool(run.url())).await;
        assert_eq!(
            claude_start(&door, &project, "refusal").await["status"].clone(),
            json!(200)
        );
        let denial = expected(&corpus_rows("rule_outcomes")["denial"]);
        // Within one turn the identical refusal repeats as its header and the collapse note.
        let mut repeat = denial.clone();
        let reason = &mut repeat["body"]["hookSpecificOutput"]["permissionDecisionReason"];
        let header = reason
            .as_str()
            .and_then(|full| full.split_once('\n'))
            .map(|(header, _)| header.to_owned())
            .expect("the corpus denial reason has a header line");
        *reason = json!(format!(
            "{header} (full reason shown earlier this turn — scroll up)."
        ));
        // The first work hook of a fresh door carries the session banner and later ones do
        // not, as measured on Python for this exact sequence (PROBE-23392, #26898).
        let mut first = denial.clone();
        first["body"]["systemMessage"] = json!("\nGobby Session ID: synthetic-app#1 (<session>)");
        let before = loop_progress(run.url());
        for attempt in 0..3 {
            let refused = deliver(
                &door,
                &format!("n-1767225600000-c1-refused-tool-{attempt}"),
                pre_tool(
                    &project,
                    "rm -rf build",
                    &format!("toolu_c1_refused_{attempt}"),
                ),
            )
            .await;
            let mut refused = refused;
            refused["body"] = scrub_session(refused["body"].take());
            let answer = if attempt == 0 { &first } else { &repeat };
            assert_eq!(
                &refused, answer,
                "attempt {attempt} is answered with the rule's refusal"
            );
        }
        assert_eq!(
            loop_progress(run.url()),
            before,
            "a refused call writes no progress row"
        );
    });
}
