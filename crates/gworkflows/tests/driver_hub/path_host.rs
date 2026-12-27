//! The delivery's path host reaches the native pass's path helpers, in conditions, templates
//! and the block-only replay of a rewritten input.

use std::path::PathBuf;
use std::sync::Arc;

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_sessions::approval_policy::AdmittedWrite;
use gobby_workflows::condition::helpers::paths::{PathHost, PlanConversation};
use gobby_workflows::condition::helpers::read_path_patterns::HostEnvironment;
use gobby_workflows::definitions::StoredRule;
use gobby_workflows::engine::driver::{
    DeliveryOwnership, DriverError, DriverInput, DriverOutcome, PassProject, RuleDriver,
};
use gobby_workflows::engine::native_driver::CheckoutRoots;
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookDecision, HookEventType, HookResponse, SessionSource};
use gobby_workflows::seams::{
    CheckoutFacts, CheckoutReadCode, NodeCheckoutBackend, NodeGitResult, NodeReadError, NodeReply,
    NodeRequest, PathFact, PathKind,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::driver_cases::{
    Admission, BlockAuditRow, ClaimMerge, DriverStore, Probe, ProbeStore, event, input, note_row,
    subject_with_store,
};
use crate::lifecycle_rewrite::{Seams, subject as lifecycle};
use crate::ownership_release::fixture_fact_reads;

const SESSION: Uuid = Uuid::from_u128(901);
const PROJECT: Uuid = Uuid::from_u128(902);
const SCRATCH: &str = "/fixture/scratch";
const CHECKOUT: &str = "/fixture/checkout";
const SPOOFED: &str = "/fixture/spoofed";
const SCRATCH_REASON: &str = "Fixture write left the host scratch root";
const PLAN_REASON: &str = "Fixture write is not the current plan artifact";
const SCRATCH_TEMPLATE: &str = "{{ temp_scratchpad_write(event.data, tool_input) }}";

/// The probe store, with one registered primary checkout for every project.
struct CheckoutStore(ProbeStore);

impl DriverStore for CheckoutStore {
    fn checkout_roots<'a>(
        &'a self,
        _origin: EpochScope,
        _project_id: Uuid,
        _overlay: Option<&'a str>,
    ) -> BoxFut<'a, Result<CheckoutRoots, DriverError>> {
        Box::pin(async {
            Ok(CheckoutRoots {
                primary: Some(CHECKOUT.into()),
                overlay: None,
            })
        })
    }

    fn load(&self, session_id: Uuid) -> BoxFut<'_, Result<Map<String, Value>, DriverError>> {
        self.0.load(session_id)
    }

    fn merge<'a>(
        &'a self,
        session_id: Uuid,
        changes: &'a Map<String, Value>,
        claims: &'a ClaimMerge,
    ) -> BoxFut<'a, Result<(), DriverError>> {
        self.0.merge(session_id, changes, claims)
    }

    fn audit<'a>(
        &'a self,
        session_id: Uuid,
        step: &'a str,
        tool_name: &'a str,
        rows: &'a [BlockAuditRow<'a>],
    ) -> BoxFut<'a, ()> {
        self.0.audit(session_id, step, tool_name, rows)
    }
}

fn rule(id: u128, name: &str, definition: Value) -> StoredRule {
    StoredRule {
        id: Uuid::from_u128(id),
        name: name.into(),
        definition: Some(definition),
        ..note_row()
    }
}

fn scratch_gate() -> StoredRule {
    rule(
        911,
        "fixture-scratch-gate",
        json!({
            "event": "before_tool",
            "mandatory": true,
            "when": "not temp_scratchpad_write(event.data, tool_input)",
            "effects": [{"type": "block", "reason": SCRATCH_REASON}],
        }),
    )
}

fn plan_gate() -> StoredRule {
    rule(
        912,
        "fixture-plan-gate",
        json!({
            "event": "before_tool",
            "mandatory": true,
            "when": "not is_current_plan_artifact(tool_input.get('file_path'), 'docs/plan.md')",
            "effects": [{"type": "block", "reason": PLAN_REASON}],
        }),
    )
}

fn scratch_value() -> StoredRule {
    rule(
        913,
        "fixture-scratch-value",
        json!({
            "event": "before_tool",
            "mandatory": true,
            "effects": [{
                "type": "set_variable",
                "variable": "fixture_scratch_write",
                "value": SCRATCH_TEMPLATE,
            }],
        }),
    )
}

/// A rewrite with a deferred proxy hook: the lifecycle replays the rewritten input only when
/// the first pass deferred one.
fn rewrite(file_path: &str) -> StoredRule {
    rule(
        914,
        "fixture-rewrite",
        json!({
            "event": "before_tool",
            "mandatory": true,
            "effects": [
                {"type": "rewrite_input", "input_updates": {"file_path": file_path}},
                {"type": "proxy_hook", "handler": "fixture-handler"},
            ],
        }),
    )
}

fn scratch_host() -> PathHost {
    PathHost {
        temp_roots: vec![PathBuf::from(SCRATCH)],
        ..PathHost::default()
    }
}

/// One Claude write delivery. `None` lends no path host, as every caller does today.
async fn deliver(
    rules: Vec<StoredRule>,
    file_path: &str,
    session: Option<Uuid>,
    project: PassProject,
    host: Option<&PathHost>,
) -> DriverOutcome {
    deliver_with(rules, file_path, session, project, host, None, SPOOFED).await
}

/// As `deliver`, with the checkout the delivery owner admitted and the caller's metadata path.
async fn deliver_with(
    rules: Vec<StoredRule>,
    file_path: &str,
    session: Option<Uuid>,
    project: PassProject,
    host: Option<&PathHost>,
    admitted: Option<&str>,
    metadata_path: &str,
) -> DriverOutcome {
    let reads = fixture_fact_reads(None, false);
    let probe = Arc::new(Probe::default());
    let driver = subject_with_store(
        rules,
        probe.clone(),
        Arc::new(lifecycle(Seams::default())),
        CheckoutStore(ProbeStore(probe)),
    );
    let mut hook = event(SessionSource::Claude);
    hook.event_type = HookEventType::BeforeTool;
    hook.data = Map::from_iter([
        ("tool_name".to_owned(), json!("Write")),
        (
            "tool_input".to_owned(),
            json!({"file_path": file_path, "content": "fixture"}),
        ),
    ]);
    // A caller-asserted checkout the driver must not adopt.
    hook.metadata
        .insert("project_path".into(), json!(metadata_path));
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut admission = Admission::default();
    let input = DriverInput {
        project,
        ownership: admitted.map(|path| DeliveryOwnership {
            reads: &reads,
            project_path: path.to_owned(),
        }),
        ..input(&mut hook, session, &classes, &mut admission)
    };
    let outcome = match host {
        Some(host) => driver.evaluate_with_path_host(input, host, None).await,
        None => driver.evaluate(input).await,
    }
    .expect("complete the admitted fixture delivery");
    assert_eq!(admission.0, 1, "the driver releases the admission slot");
    outcome
}

fn blocked_by(outcome: &DriverOutcome, reason: &str) -> bool {
    outcome.response.decision == HookDecision::Block
        && outcome
            .response
            .reason
            .as_deref()
            .is_some_and(|text| text.contains(reason))
}

#[tokio::test]
async fn delivered_host_answers_path_conditions_and_no_host_stays_conservative() {
    let host = scratch_host();
    let inside = format!("{SCRATCH}/note.md");
    let session = Some(SESSION);
    let global = PassProject::GlobalOnly;

    let admitted = deliver(vec![scratch_gate()], &inside, session, global, Some(&host)).await;
    assert_eq!(
        admitted.response.decision,
        HookDecision::Allow,
        "the lent host's temp root admits the write: {:?}",
        admitted.response.reason,
    );

    // Another host answers from its own roots: no temp root, so the write is outside.
    let empty = PathHost::default();
    let other = deliver(vec![scratch_gate()], &inside, session, global, Some(&empty)).await;
    assert!(blocked_by(&other, SCRATCH_REASON));

    let outside = deliver(
        vec![scratch_gate()],
        "/fixture/elsewhere/note.md",
        session,
        global,
        Some(&host),
    )
    .await;
    assert!(blocked_by(&outside, SCRATCH_REASON));

    // Today's entry lends no host: the helper is unavailable and the block rule fails closed.
    let unhosted = deliver(vec![scratch_gate()], &inside, session, global, None).await;
    assert!(blocked_by(&unhosted, SCRATCH_REASON));
}

#[tokio::test]
async fn delivered_host_renders_template_path_helpers() {
    let host = scratch_host();
    let inside = format!("{SCRATCH}/note.md");
    let global = PassProject::GlobalOnly;

    let hosted = deliver(
        vec![scratch_value()],
        &inside,
        Some(SESSION),
        global,
        Some(&host),
    )
    .await;
    assert_eq!(
        hosted.eager_changes.get("fixture_scratch_write"),
        Some(&json!(true)),
    );

    // Without a host the render fails and the template's own text is kept.
    let unhosted = deliver(vec![scratch_value()], &inside, Some(SESSION), global, None).await;
    assert_eq!(
        unhosted.eager_changes.get("fixture_scratch_write"),
        Some(&json!(SCRATCH_TEMPLATE)),
    );
}

#[tokio::test]
async fn block_only_replay_reads_the_rewritten_input_through_the_lent_host() {
    let host = scratch_host();
    let inside = format!("{SCRATCH}/note.md");
    let global = PassProject::GlobalOnly;

    let kept = deliver(
        vec![scratch_gate(), rewrite(&format!("{SCRATCH}/other.md"))],
        &inside,
        Some(SESSION),
        global,
        Some(&host),
    )
    .await;
    assert_eq!(
        kept.response.decision,
        HookDecision::Allow,
        "the replay of a rewrite inside the temp root admits it: {:?}",
        kept.response.reason,
    );
    assert!(
        kept.response.modified_input.is_some(),
        "the rewrite applied"
    );

    let moved = deliver(
        vec![scratch_gate(), rewrite("/fixture/elsewhere/note.md")],
        &inside,
        Some(SESSION),
        global,
        Some(&host),
    )
    .await;
    assert!(
        blocked_by(&moved, SCRATCH_REASON),
        "the replay reads the rewritten path: {:?} {:?} {:?}",
        moved.response.decision,
        moved.response.reason,
        moved.response.modified_input,
    );
}

#[test]
fn a_block_only_rewrite_recheck_counts_as_lookahead() {
    let Some(db) = super::migrated_database() else {
        return;
    };
    super::seed_step_fixture(db.url(), SESSION);
    let pool = super::fixture_pool(db.url());
    let driver = subject_with_store(
        vec![scratch_gate(), rewrite("/fixture/elsewhere/note.md")],
        Arc::new(Probe::default()),
        Arc::new(lifecycle(Seams::default())),
        super::HubDriverStore::new(&pool),
    );
    let host = scratch_host();
    let mut hook = event(SessionSource::Claude);
    hook.event_type = HookEventType::BeforeTool;
    hook.data = Map::from_iter([
        ("tool_name".into(), json!("Write")),
        (
            "tool_input".into(),
            json!({"file_path": format!("{SCRATCH}/note.md"), "content": "fixture"}),
        ),
    ]);
    let classes = ToolClassPolicy::default();
    let mut admission = Admission::default();
    super::fixture_runtime().block_on(async {
        let outcome = driver
            .evaluate_with_path_host(
                input(&mut hook, Some(SESSION), &classes, &mut admission),
                &host,
                None,
            )
            .await
            .expect("complete the rewrite and recheck");
        assert!(blocked_by(&outcome, SCRATCH_REASON));
        super::block_metrics::assert_metrics(
            &pool,
            Some(SESSION),
            &[("fixture-scratch-gate", true)],
        )
        .await;
    });
}

#[tokio::test]
async fn plan_project_is_the_admitted_checkout_never_the_callers() {
    // The caller's host and metadata both name another checkout.
    let host = PathHost {
        plan_project_path: Some(SPOOFED.into()),
        ..PathHost::default()
    };
    let project = PassProject::Project(PROJECT);
    let session = Some(SESSION);

    let admitted = deliver_with(
        vec![plan_gate()],
        &format!("{CHECKOUT}/docs/plan.md"),
        session,
        project,
        Some(&host),
        Some(CHECKOUT),
        SPOOFED,
    )
    .await;
    assert_eq!(
        admitted.response.decision,
        HookDecision::Allow,
        "the admitted checkout anchors the plan artifact: {:?}",
        admitted.response.reason,
    );

    let spoofed = deliver_with(
        vec![plan_gate()],
        &format!("{SPOOFED}/docs/plan.md"),
        session,
        project,
        Some(&host),
        Some(CHECKOUT),
        SPOOFED,
    )
    .await;
    assert!(blocked_by(&spoofed, PLAN_REASON));

    // Without an admitted checkout the plan project stays absent, even with a registered row.
    let unadmitted = deliver(
        vec![plan_gate()],
        &format!("{CHECKOUT}/docs/plan.md"),
        session,
        project,
        Some(&host),
    )
    .await;
    assert!(blocked_by(&unadmitted, PLAN_REASON));
}

#[tokio::test]
async fn a_real_unrelated_checkout_in_caller_metadata_is_never_the_plan_project() {
    // This crate's own checkout exists and answers git, so the driver's worktree root would
    // adopt it from the caller's metadata path.
    let real = env!("CARGO_MANIFEST_DIR");
    let toplevel = std::process::Command::new("git")
        .args(["-C", real, "rev-parse", "--show-toplevel"])
        .output()
        .expect("read the fixture checkout's toplevel");
    let toplevel = String::from_utf8(toplevel.stdout).expect("a UTF-8 toplevel");
    let file_path = format!("{}/docs/plan.md", toplevel.trim());
    let host = PathHost::default();
    for project in [PassProject::GlobalOnly, PassProject::Project(PROJECT)] {
        let outcome = deliver_with(
            vec![plan_gate()],
            &file_path,
            Some(SESSION),
            project,
            Some(&host),
            None,
            real,
        )
        .await;
        assert!(blocked_by(&outcome, PLAN_REASON), "{project:?}");
    }
}

#[tokio::test]
async fn unbound_session_reads_the_same_lent_host() {
    let host = scratch_host();
    let inside = format!("{SCRATCH}/note.md");
    let global = PassProject::GlobalOnly;

    let hosted = deliver(vec![scratch_gate()], &inside, None, global, Some(&host)).await;
    assert_eq!(
        hosted.response.decision,
        HookDecision::Allow,
        "path helpers need no session: {:?}",
        hosted.response.reason,
    );

    let unhosted = deliver(vec![scratch_gate()], &inside, None, global, None).await;
    assert!(blocked_by(&unhosted, SCRATCH_REASON));
}

// --- Path helpers that really evaluate keep denying (ruling addendum r1, A2 and A3) -------

/// The lent credential root. Its value carries a sentinel, so an expanded `$GOBBY_HOME`
/// is recognizable wherever it might leak.
const GOBBY_HOME: &str = "/fixture/gobby-home-sentinel-7f3a";
const SENTINEL: &str = "sentinel-7f3a";
const USER_HOME: &str = "/fixture/home";
const ALLOWED: &str = "/fixture/checkout/allowed/";
const DENIED: &str = "Fixture path policy denied the call";

fn credential_host() -> PathHost {
    PathHost {
        resolved_home: PathBuf::from(USER_HOME),
        environment: HostEnvironment::new([
            ("HOME".into(), USER_HOME.into()),
            ("GOBBY_HOME".into(), GOBBY_HOME.into()),
        ]),
        credential_roots: vec![
            PathBuf::from(GOBBY_HOME),
            PathBuf::from(format!("{USER_HOME}/.gobby")),
        ],
        ..scratch_host()
    }
}

fn denial(when: &str) -> StoredRule {
    rule(
        915,
        "fixture-path-denial",
        json!({
            "event": "before_tool",
            "mandatory": true,
            "when": when,
            "effects": [{"type": "block", "reason": DENIED}],
        }),
    )
}

#[derive(Clone, Default)]
struct CapturedLog(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for CapturedLog {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("captured log")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// One delivery of `tool` with a lent host and the admitted checkout, with its captured log.
async fn deliver_tool(
    rule: StoredRule,
    tool: &str,
    tool_input: Value,
    host: &PathHost,
) -> (DriverOutcome, String) {
    let log = CapturedLog::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let reads = fixture_fact_reads(None, false);
    let probe = Arc::new(Probe::default());
    let driver = subject_with_store(
        vec![rule],
        probe.clone(),
        Arc::new(lifecycle(Seams::default())),
        CheckoutStore(ProbeStore(probe)),
    );
    let mut hook = event(SessionSource::Claude);
    hook.event_type = HookEventType::BeforeTool;
    hook.data = Map::from_iter([
        ("tool_name".to_owned(), json!(tool)),
        ("tool_input".to_owned(), tool_input),
    ]);
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut admission = Admission::default();
    let input = DriverInput {
        project: PassProject::Project(PROJECT),
        ownership: Some(DeliveryOwnership {
            reads: &reads,
            project_path: CHECKOUT.to_owned(),
        }),
        ..input(&mut hook, Some(SESSION), &classes, &mut admission)
    };
    let outcome = driver
        .evaluate_with_path_host(input, host, None)
        .await
        .expect("complete the admitted fixture delivery");
    let text = String::from_utf8_lossy(&log.0.lock().expect("captured log")).into_owned();
    (outcome, text)
}

async fn assert_decisions(when: &str, rows: &[(&str, Value, HookDecision)]) {
    let host = credential_host();
    for (tool, tool_input, expected) in rows {
        let (outcome, _) = deliver_tool(denial(when), tool, tool_input.clone(), &host).await;
        assert_eq!(
            outcome.response.decision, *expected,
            "{when} for {tool} {tool_input}: {:?}",
            outcome.response.reason
        );
    }
}

#[tokio::test]
async fn credential_file_access_denies_credential_reads_and_writes() {
    assert_decisions(
        "credential_file_access(event.data, tool_input)",
        &[
            (
                "Read",
                json!({"file_path": format!("{GOBBY_HOME}/bootstrap.yaml")}),
                HookDecision::Block,
            ),
            (
                "Read",
                json!({"file_path": format!("{USER_HOME}/.gobby/.secret_salt")}),
                HookDecision::Block,
            ),
            (
                "Write",
                json!({"file_path": format!("{USER_HOME}/.gobby/.secret_salt"), "content": "x"}),
                HookDecision::Block,
            ),
            (
                "Read",
                json!({"file_path": format!("{CHECKOUT}/src/main.rs")}),
                HookDecision::Allow,
            ),
        ],
    )
    .await;
}

#[tokio::test]
async fn write_paths_within_denies_a_write_outside_its_directories() {
    assert_decisions(
        &format!("not write_paths_within(event.data, tool_input, ['{ALLOWED}'])"),
        &[
            (
                "Write",
                json!({"file_path": format!("{ALLOWED}note.md"), "content": "x"}),
                HookDecision::Allow,
            ),
            (
                "Write",
                json!({"file_path": format!("{CHECKOUT}/src/main.rs"), "content": "x"}),
                HookDecision::Block,
            ),
        ],
    )
    .await;
}

#[tokio::test]
async fn plan_write_paths_allowed_denies_a_write_outside_the_plan_artifacts() {
    assert_decisions(
        "not plan_write_paths_allowed(tool_input, source)",
        &[
            (
                "Write",
                json!({"file_path": format!("{CHECKOUT}/.gobby/plans/fixture.md"), "content": "x"}),
                HookDecision::Allow,
            ),
            (
                "Write",
                json!({"file_path": format!("{CHECKOUT}/src/main.rs"), "content": "x"}),
                HookDecision::Block,
            ),
        ],
    )
    .await;
}

// --- The note of an admitted plan write ---------------------------------------------------

const WORKSPACE: &str = "/fixture/workspace";
const PLAN_CHECK: &str = "plan_write_paths_allowed(tool_input, source, \
     plan_files={'claude': ['~/.claude/plans/*.md', '~/.claude/own/{conversation}/*.md']})";

fn plan_host() -> PathHost {
    PathHost {
        plan_provider_dirs: vec![("claude".into(), ".claude".into())],
        plan_conversation: PlanConversation::Unchecked,
        ..credential_host()
    }
}

/// A rule that lets a plan write or a workspace write through and blocks every other one.
fn plan_writes(check: &str) -> StoredRule {
    denial(&format!(
        "not {check} and not write_paths_within(event.data, tool_input, ['{WORKSPACE}'])"
    ))
}

fn other(id: u128, when: &str, effect: Value) -> StoredRule {
    rule(
        id,
        "fixture-other",
        json!({"event": "before_tool", "mandatory": true, "when": when, "effects": [effect]}),
    )
}

/// One Claude write of a terminal, or of a web chat.
async fn plan_delivery(rules: Vec<StoredRule>, file_path: &str, web_chat: bool) -> HookResponse {
    let reads = fixture_fact_reads(None, false);
    let probe = Arc::new(Probe::default());
    let driver = subject_with_store(
        rules,
        probe.clone(),
        Arc::new(lifecycle(Seams::default())),
        CheckoutStore(ProbeStore(probe)),
    );
    let mut hook = event(SessionSource::Claude);
    hook.event_type = HookEventType::BeforeTool;
    hook.data = Map::from_iter([
        ("tool_name".to_owned(), json!("Write")),
        (
            "tool_input".to_owned(),
            json!({"file_path": file_path, "content": "x", "plan_write": [file_path]}),
        ),
        ("plan_write".to_owned(), json!([file_path])),
    ]);
    if web_chat {
        hook.metadata
            .insert("session_type".into(), json!("web_chat"));
    }
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut admission = Admission::default();
    let input = DriverInput {
        project: PassProject::Project(PROJECT),
        ownership: Some(DeliveryOwnership {
            reads: &reads,
            project_path: CHECKOUT.to_owned(),
        }),
        ..input(&mut hook, Some(SESSION), &classes, &mut admission)
    };
    driver
        .evaluate_with_path_host(input, &plan_host(), None)
        .await
        .expect("complete the admitted fixture delivery")
        .response
}

#[tokio::test]
async fn an_admitted_plan_write_is_noted_with_its_resolved_target() {
    let project_plan = format!("{CHECKOUT}/.gobby/plans/a.md");
    let provider_plan = format!("{USER_HOME}/.claude/plans/a.md");
    let workspace = format!("{WORKSPACE}/a.txt");
    for (written, target, is_plan) in [
        (project_plan.as_str(), project_plan.as_str(), true),
        (".gobby/plans/a.md", &project_plan, true),
        ("~/.claude/plans/a.md", &provider_plan, true),
        // The whole condition counts, so a write its other part admits is noted too. It is no
        // plan.
        (&workspace, &workspace, false),
    ] {
        let response = plan_delivery(vec![plan_writes(PLAN_CHECK)], written, true).await;
        assert_eq!(response.decision, HookDecision::Allow, "{written}");
        assert_eq!(
            response.plan_write,
            Some(AdmittedWrite {
                targets: vec![PathBuf::from(target)],
                is_plan,
            }),
            "{written}"
        );
    }
}

/// The rules and cases that the Python engine shares. No command runs.
fn shell_table() -> Value {
    serde_json::from_str(include_str!(
        "../../../../tests/fixtures/plan_shell_writes.json"
    ))
    .expect("shared shell cases")
}

/// One terminal call under the rule for recognized writes, and the stricter one when it is on.
async fn shell_decision(
    table: &Value,
    tool: &str,
    tool_input: Value,
    strict: bool,
    planning: bool,
) -> HookDecision {
    shell_decision_from(EpochScope::Local, table, tool, tool_input, strict, planning).await
}

/// As `shell_decision`, for a session on the hub or on [`NODE`].
async fn shell_decision_from(
    origin: EpochScope,
    table: &Value,
    tool: &str,
    tool_input: Value,
    strict: bool,
    planning: bool,
) -> HookDecision {
    let shared = |id: u128, name: &str| {
        let when = table[name]["when"].as_str().expect("shared condition");
        let block = json!({"type": "block", "tools": table[name]["tools"], "reason": DENIED});
        other(id, &when.replace("{workspace}", WORKSPACE), block)
    };
    let mut rules = vec![shared(941, "writes")];
    if strict {
        rules.push(shared(942, "unproven"));
    }
    let reads = fixture_fact_reads(None, false);
    let probe = Arc::new(Probe::default());
    probe
        .persisted
        .lock()
        .expect("fixture variables")
        .insert("plan_mode".into(), json!(planning));
    let driver = subject_with_store(
        rules,
        probe.clone(),
        Arc::new(lifecycle(Seams::default())),
        CheckoutStore(ProbeStore(probe)),
    )
    .with_node_checkout(|| Box::new(NodeDisk));
    let mut hook = event(SessionSource::Claude);
    hook.event_type = HookEventType::BeforeTool;
    hook.cwd = matches!(origin, EpochScope::Remote(_)).then(|| CHECKOUT.into());
    hook.data = Map::from_iter([
        ("tool_name".to_owned(), json!(tool)),
        ("tool_input".to_owned(), tool_input),
        ("cwd".to_owned(), json!(CHECKOUT)),
    ]);
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut admission = Admission::default();
    let input = DriverInput {
        project: PassProject::Project(PROJECT),
        checkout_origin: origin,
        ownership: Some(DeliveryOwnership {
            reads: &reads,
            project_path: CHECKOUT.to_owned(),
        }),
        ..input(&mut hook, Some(SESSION), &classes, &mut admission)
    };
    driver
        .evaluate_with_path_host(input, &plan_host(), None)
        .await
        .expect("complete the admitted fixture delivery")
        .response
        .decision
}

const NODE: Uuid = Uuid::from_u128(903);
const NODE_HOME: &str = "/fixture/node-home";

/// The disk of [`NODE`]: another home than the hub's, two links and one link loop.
struct NodeDisk;

impl NodeCheckoutBackend for NodeDisk {
    fn read(&mut self, machine: Uuid, request: NodeRequest) -> Result<NodeReply, NodeReadError> {
        assert_eq!(machine, NODE);
        let NodeRequest::Files { cwd, paths, .. } = request else {
            return Ok(NodeReply::Git(NodeGitResult {
                exit_code: Some(128),
                timed_out: false,
                stdout: Vec::new(),
                stderr: "fatal: not a git repository".into(),
                truncated: false,
            }));
        };
        let settings = format!("{NODE_HOME}/.claude/settings.json");
        let plan = format!("{NODE_HOME}/.claude/plans/a.md");
        let files = paths
            .into_iter()
            .map(|path| {
                let absolute = match path.strip_prefix('~') {
                    Some(rest) => format!("{NODE_HOME}{rest}"),
                    None if path.starts_with('/') => path.clone(),
                    None => format!("{cwd}/{path}"),
                };
                let resolved = match absolute.strip_prefix(NODE_HOME) {
                    Some("/.claude/plans/to-settings.md") => settings.clone(),
                    Some("/.claude/plans/loop.md") => {
                        return Err(NodeReadError::Command(CheckoutReadCode::LinkLoop));
                    }
                    None if absolute == format!("{CHECKOUT}/src/to-plan.md") => plan.clone(),
                    _ => absolute,
                };
                let kind = if resolved == CHECKOUT {
                    PathKind::Dir
                } else if resolved.starts_with(CHECKOUT) {
                    PathKind::Missing
                } else {
                    PathKind::Outside
                };
                Ok(PathFact {
                    path,
                    resolved,
                    kind,
                    checkout_root: None,
                    git_common_dir: None,
                    project_root: None,
                    project_id: None,
                    data: None,
                    truncated: false,
                })
            })
            .collect::<Result<_, _>>()?;
        Ok(NodeReply::Files(CheckoutFacts {
            root: CHECKOUT.into(),
            project_id: PROJECT.to_string(),
            home: NODE_HOME.into(),
            temp_dir: "/fixture/node-temp".into(),
            files,
        }))
    }
}

/// A node session's shell call is classified on the hub and its targets resolve on the node.
/// The last four rows are paths for which the two machines give different answers.
#[tokio::test]
async fn plan_mode_judges_a_node_sessions_shell_call_on_the_nodes_paths() {
    let table = shell_table();
    let mut wrong = Vec::new();
    for (command, on_hub, on_node, on_node_strict) in [
        ("ls", true, true, true),
        ("./build.sh", true, true, false),
        ("cargo test", true, true, false),
        ("echo x > ~/.claude/plans/a.md", true, true, false),
        ("echo x > .gobby/plans/a.md", true, true, false),
        ("echo x > src/a.py", false, false, false),
        ("echo x > ~/.claude/settings.json", false, false, false),
        ("echo x > $TARGET", false, false, false),
        ("git apply a.patch", false, false, false),
        (
            "echo x > ~/.claude/plans/to-settings.md",
            true,
            false,
            false,
        ),
        ("echo x > ~/.claude/plans/loop.md", true, false, false),
        ("echo x > src/to-plan.md", false, true, false),
        (
            "echo x > /fixture/node-home/.claude/plans/a.md",
            false,
            true,
            false,
        ),
    ] {
        let node = EpochScope::Remote(NODE);
        for (place, origin, strict, planning, allowed) in [
            ("hub", EpochScope::Local, false, true, on_hub),
            ("node", node, false, true, on_node),
            ("node, strict", node, true, true, on_node_strict),
            ("node, not planning", node, true, false, true),
        ] {
            let call = json!({"command": command});
            let actual = shell_decision_from(origin, &table, "Bash", call, strict, planning).await;
            let expected = if allowed {
                HookDecision::Allow
            } else {
                HookDecision::Block
            };
            if actual != expected {
                wrong.push(format!("{place}, {command}: {actual:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[tokio::test]
async fn plan_mode_judges_a_shell_call_by_the_setting() {
    let table = shell_table();
    let mut wrong = Vec::new();
    for (group, tool) in [
        ("commands", "Bash"),
        ("monitor_commands", "Monitor"),
        ("structured_writes", "Write"),
    ] {
        for row in table[group].as_array().expect("shared rows") {
            let tool_input = match row["command"].as_str() {
                Some(command) => json!({"command": command.replace("{workspace}", WORKSPACE)}),
                None => json!({"file_path": row["file"], "content": "x"}),
            };
            for (setting, strict) in [("default", false), ("strict", true)] {
                let expected = if row[setting].as_bool().expect("shared answer") {
                    HookDecision::Allow
                } else {
                    HookDecision::Block
                };
                for (planning, expected) in [(true, expected), (false, HookDecision::Allow)] {
                    let actual =
                        shell_decision(&table, tool, tool_input.clone(), strict, planning).await;
                    if actual != expected {
                        wrong.push(format!(
                            "{setting}, planning {planning}, {tool} {tool_input}: {actual:?}"
                        ));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[tokio::test]
async fn every_shell_tool_name_reaches_both_rules() {
    let table = shell_table();
    for tool in table["shell_tools"].as_array().expect("shared names") {
        let tool = tool.as_str().expect("shared name");
        for (command, strict, expected) in [
            (
                "echo x > ~/.claude/settings.json",
                false,
                HookDecision::Block,
            ),
            ("./build.sh", false, HookDecision::Allow),
            ("./build.sh", true, HookDecision::Block),
        ] {
            let call = json!({"command": command});
            let actual = shell_decision(&table, tool, call, strict, true).await;
            assert_eq!(actual, expected, "{tool}, strict {strict}: {command}");
        }
    }
}

/// A working directory that cannot be resolved leaves the write's repository scope unknown.
/// Python resolves such a directory without an error, so the shared table has no row for it.
#[cfg(unix)]
#[tokio::test]
async fn a_file_edit_of_unknown_scope_is_judged_by_its_target() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let link = directory.path().join("loop");
    std::os::unix::fs::symlink(&link, &link).expect("a link to itself");
    let table = shell_table();
    for (file, expected) in [
        ("~/.claude/plans/a.md", HookDecision::Allow),
        ("~/.claude/settings.json", HookDecision::Block),
    ] {
        let call = json!({"file_path": file, "content": "x", "cwd": link});
        let actual = shell_decision(&table, "Write", call, false, true).await;
        assert_eq!(actual, expected, "{file}");
    }
}

#[tokio::test]
async fn a_write_is_a_plan_only_when_every_check_that_ran_said_yes() {
    let block = json!({"type": "block", "reason": "Fixture refusal"});
    let narrow = "plan_write_paths_allowed(tool_input, source, \
                  plan_files={'claude': ['~/.claude/own/*.md']})";
    let unlisted = "plan_write_paths_allowed(tool_input, source, plan_files={'claude': ['*']})";
    let within = format!("write_paths_within(event.data, tool_input, ['{USER_HOME}/.claude'])");
    let blocks = |id: u128, check: &str| {
        let when = format!("not {check} and not {within}");
        other(id, &when, block.clone())
    };
    let yes = || blocks(931, PLAN_CHECK);
    let no = || blocks(932, narrow);
    for (case, rules, is_plan) in [
        ("yes alone", vec![yes()], true),
        ("no alone", vec![no()], false),
        ("yes, then no", vec![yes(), no()], false),
        ("no, then yes", vec![no(), yes()], false),
        (
            "yes, then no in a rule that does not apply",
            vec![
                yes(),
                other(934, &format!("not {narrow} and False"), block.clone()),
            ],
            false,
        ),
        // A check without a valid list resolves nothing, so only the first rule leaves targets.
        (
            "yes, then no valid list",
            vec![yes(), blocks(933, unlisted)],
            false,
        ),
        (
            "both answers in one rule",
            vec![denial(&format!("not {narrow} and not {PLAN_CHECK}"))],
            false,
        ),
    ] {
        let written = format!("{USER_HOME}/.claude/plans/a.md");
        let response = plan_delivery(rules, &written, true).await;
        assert_eq!(response.decision, HookDecision::Allow, "{case}");
        assert_eq!(
            response.plan_write,
            Some(AdmittedWrite {
                targets: vec![PathBuf::from(written)],
                is_plan,
            }),
            "{case}"
        );
    }
}

#[tokio::test]
async fn only_a_clean_pass_of_a_blocking_plan_write_rule_leaves_a_note() {
    let plan = format!("{CHECKOUT}/.gobby/plans/a.md");
    let source = format!("{CHECKOUT}/src/main.rs");
    let set = json!({"type": "set_variable", "variable": "plan_write", "value": [plan]});
    let block = json!({"type": "block", "reason": "Fixture refusal"});
    let checks = || plan_writes(PLAN_CHECK);
    let off = |check: &str| denial(&format!("1 == 2 and not {check}"));
    let (allow, blocked) = (HookDecision::Allow, HookDecision::Block);
    for (case, rules, path, decision) in [
        ("no rule", vec![], &plan, allow),
        (
            "another rule",
            vec![other(921, "1 == 1", set.clone())],
            &plan,
            allow,
        ),
        ("the check never ran", vec![off(PLAN_CHECK)], &plan, allow),
        (
            "something else kept the rule from firing",
            vec![denial(&format!("not {PLAN_CHECK} and 1 == 2"))],
            &source,
            allow,
        ),
        (
            "a yes that is a reason to block",
            vec![denial(&format!(
                "write_paths_within(event.data, tool_input, ['{CHECKOUT}/src']) \
                 and not {PLAN_CHECK} and 1 == 2"
            ))],
            &source,
            allow,
        ),
        (
            "a rule that needs another yes to block",
            vec![denial(&format!(
                "write_paths_within(event.data, tool_input, ['{CHECKOUT}/.gobby']) \
                 and not {PLAN_CHECK}"
            ))],
            &plan,
            allow,
        ),
        (
            "a rule that fails without the yes",
            vec![denial(&format!("not {PLAN_CHECK} and 1 // 0 == 1"))],
            &plan,
            allow,
        ),
        (
            "a rule that does not block",
            vec![other(922, &format!("not {PLAN_CHECK}"), set.clone())],
            &plan,
            allow,
        ),
        (
            "no list",
            vec![plan_writes("plan_write_paths_allowed(tool_input, source)")],
            &plan,
            allow,
        ),
        (
            "a broken list",
            vec![plan_writes(
                "plan_write_paths_allowed(tool_input, source, \
                 plan_files={'claude': ['~/.claude/*']})",
            )],
            &plan,
            blocked,
        ),
        ("a refused path", vec![checks()], &source, blocked),
        (
            "another rule blocks",
            vec![checks(), other(923, "1 == 1", block.clone())],
            &plan,
            blocked,
        ),
        (
            "another rule fails",
            vec![
                checks(),
                other(924, "no_such_helper(tool_input)", set.clone()),
            ],
            &plan,
            allow,
        ),
        (
            "another rule failed before it",
            vec![
                other(925, "no_such_helper(tool_input)", set.clone()),
                checks(),
            ],
            &plan,
            allow,
        ),
    ] {
        let response = plan_delivery(rules, path, true).await;
        assert_eq!(response.decision, decision, "{case}: {:?}", response.reason);
        assert_eq!(response.plan_write, None, "{case}");
    }
}

/// A chat does not pass its provider's conversation id yet, so no file kept by conversation
/// counts there. A terminal's hook never carries one.
#[tokio::test]
async fn a_plan_file_kept_by_conversation_counts_for_a_terminal_and_not_for_a_chat() {
    let path = "~/.claude/own/any-conversation/plan.md";
    for (web_chat, expected) in [(false, HookDecision::Allow), (true, HookDecision::Block)] {
        let response = plan_delivery(vec![plan_writes(PLAN_CHECK)], path, web_chat).await;
        assert_eq!(response.decision, expected, "web chat: {web_chat}");
    }
}

/// A tool path naming a hub environment variable expands for the policy check only; the
/// expanded value reaches no refusal, rendered reason or log line. The name is top-level
/// only, so the block depends on the expansion: the same name under an unexpanded path that
/// is no credential root is allowed.
#[tokio::test]
async fn an_expanded_environment_path_never_reaches_refusals_or_logs() {
    let host = credential_host();
    let when = "credential_file_access(event.data, tool_input)";
    let (outcome, log) = deliver_tool(
        denial(when),
        "Read",
        json!({"file_path": "$GOBBY_HOME/bootstrap.yaml"}),
        &host,
    )
    .await;
    assert_eq!(
        outcome.response.decision,
        HookDecision::Block,
        "the expanded root's top-level credential is denied: {:?}",
        outcome.response.reason
    );
    let reason = outcome.response.reason.unwrap_or_default();
    for text in [reason.as_str(), log.as_str()] {
        assert!(!text.contains(SENTINEL), "expanded path leaked:\n{text}");
    }

    let (control, _) = deliver_tool(
        denial(when),
        "Read",
        json!({"file_path": "/fixture/elsewhere/bootstrap.yaml"}),
        &host,
    )
    .await;
    assert_eq!(
        control.response.decision,
        HookDecision::Allow,
        "a top-level name outside every credential root is allowed: {:?}",
        control.response.reason
    );
}
