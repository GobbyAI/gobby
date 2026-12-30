use std::{future::ready, sync::Mutex, time::Duration};

use super::*;
use crate::hook_handlers::test_support::{event, logged};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_workflows::event::{HookDecision, HookEventType, SessionSource};
use serde_json::json;

const SESSION: Uuid = Uuid::from_u128(26579);
const PROJECT: &str = "fixture-project";
const CWD: &str = "/fixture/checkout";
const OWNERSHIP_REFUSAL: &str = "Fixture ownership refusal";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    Project,
    Grok,
    Turn,
    SkillUnavailable,
    SkillUnreadable,
    SkillUnexpected,
    Progress,
    BindingRefused,
    BindingUnexpected,
    EditRefused,
    EditUnexpected,
    GitFalse,
    GitRefused,
    GitUnexpected,
    Cancel,
    Release,
    Complete,
    Shell,
}

#[derive(Clone, Debug, PartialEq)]
enum Call {
    Admission,
    Project(Option<String>),
    Grok,
    Turn(BeforeToolTurn),
    Skill(Map<String, Value>, Option<String>, Option<Uuid>),
    Progress(String, Value),
    Binding,
    Reserve,
    Git(String, Vec<String>),
    Cancel(String),
    Release,
    Complete(Option<Value>),
    Shell,
}

#[derive(Default)]
struct Ports {
    admission: BeforeToolAdmission,
    calls: Mutex<Vec<Call>>,
    faults: Vec<Fault>,
    skill: Option<HookResponse>,
}

impl Ports {
    fn bound() -> Self {
        Self {
            admission: BeforeToolAdmission {
                session_id: Some(SESSION),
                project_id: Some(PROJECT.into()),
                has_progress_tracker: true,
                has_ownership_store: true,
                ..Default::default()
            },
            ..Self::default()
        }
    }

    fn fault(mut self, fault: Fault) -> Self {
        self.faults.push(fault);
        self
    }

    fn with_git(mut self, execution: Option<&str>) -> Self {
        self.admission.git_operation_roots = Some(vec![CWD.into(), "/fixture/other".into()]);
        self.admission.execution_id = execution.map(str::to_owned);
        self
    }

    fn record(&self, call: Call) {
        self.calls.lock().unwrap().push(call);
    }

    fn effect(&self, fault: Fault) -> Result<(), HandlerError> {
        if self.faults.contains(&fault) {
            Err(effect_error(fault))
        } else {
            Ok(())
        }
    }

    fn ownership(&self, refused: Fault, unexpected: Fault) -> Result<(), BeforeToolOwnershipError> {
        if self.faults.contains(&refused) {
            Err(BeforeToolOwnershipError::Refused(OWNERSHIP_REFUSAL.into()))
        } else {
            self.effect(unexpected)
                .map_err(BeforeToolOwnershipError::Handler)
        }
    }
}

fn effect_error(fault: Fault) -> HandlerError {
    HandlerError::Handler {
        message: format!("fixture {fault:?} failure"),
    }
}

fn result<T: Send + 'static>(value: T) -> BoxFut<'static, T> {
    Box::pin(ready(value))
}

impl BeforeToolPorts for Ports {
    fn admission(&self, _: &HookEvent) -> BeforeToolAdmission {
        self.record(Call::Admission);
        self.admission.clone()
    }

    fn resolve_project<'a>(
        &'a self,
        cwd: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<String>, HandlerError>> {
        self.record(Call::Project(cwd.map(str::to_owned)));
        result(self.effect(Fault::Project).map(|()| Some(PROJECT.into())))
    }

    fn bind_grok_subagent<'a>(
        &'a self,
        _: &'a mut HookEvent,
        session: Uuid,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        assert_eq!(session, SESSION);
        self.record(Call::Grok);
        result(self.effect(Fault::Grok))
    }

    fn transition_turn<'a>(
        &'a self,
        _: &'a HookEvent,
        session: Uuid,
        transition: BeforeToolTurn,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        assert_eq!(session, SESSION);
        self.record(Call::Turn(transition));
        result(self.effect(Fault::Turn))
    }

    fn resolve_skill<'a>(
        &'a self,
        input: &'a Map<String, Value>,
        project: Option<&'a str>,
        session: Option<Uuid>,
    ) -> BoxFut<'a, Result<Option<HookResponse>, BeforeToolSkillError>> {
        self.record(Call::Skill(
            input.clone(),
            project.map(str::to_owned),
            session,
        ));
        let outcome = if self.faults.contains(&Fault::SkillUnavailable) {
            Err(BeforeToolSkillError::Unavailable)
        } else if self.faults.contains(&Fault::SkillUnreadable) {
            Err(BeforeToolSkillError::Unreadable)
        } else {
            self.effect(Fault::SkillUnexpected)
                .map(|()| self.skill.clone())
                .map_err(BeforeToolSkillError::Handler)
        };
        result(outcome)
    }

    fn record_tool_start<'a>(
        &'a self,
        session: Uuid,
        tool: &'a str,
        input: &'a Value,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        assert_eq!(session, SESSION);
        self.record(Call::Progress(tool.into(), input.clone()));
        result(self.effect(Fault::Progress))
    }

    fn start_task_binding<'a>(
        &'a self,
        _: &'a HookEvent,
        session: Uuid,
    ) -> BoxFut<'a, Result<(), BeforeToolOwnershipError>> {
        assert_eq!(session, SESSION);
        self.record(Call::Binding);
        result(self.ownership(Fault::BindingRefused, Fault::BindingUnexpected))
    }

    fn reserve_edit_path<'a>(
        &'a self,
        _: &'a HookEvent,
        session: Uuid,
    ) -> BoxFut<'a, Result<(), BeforeToolOwnershipError>> {
        assert_eq!(session, SESSION);
        self.record(Call::Reserve);
        result(self.ownership(Fault::EditRefused, Fault::EditUnexpected))
    }

    fn begin_git_operation<'a>(
        &'a self,
        session: Uuid,
        execution: &'a str,
        roots: &'a [&'a str],
    ) -> BoxFut<'a, Result<bool, BeforeToolOwnershipError>> {
        assert_eq!(session, SESSION);
        self.record(Call::Git(
            execution.into(),
            roots.iter().map(|root| (*root).into()).collect(),
        ));
        result(
            self.ownership(Fault::GitRefused, Fault::GitUnexpected)
                .map(|()| !self.faults.contains(&Fault::GitFalse)),
        )
    }

    fn cancel_git_operation<'a>(
        &'a self,
        session: Uuid,
        execution: &'a str,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        assert_eq!(session, SESSION);
        self.record(Call::Cancel(execution.into()));
        result(self.effect(Fault::Cancel))
    }

    fn release_edit_path<'a>(
        &'a self,
        _: &'a HookEvent,
        session: Uuid,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        assert_eq!(session, SESSION);
        self.record(Call::Release);
        result(self.effect(Fault::Release))
    }

    fn complete_task_binding<'a>(
        &'a self,
        event: &'a HookEvent,
        session: Uuid,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        assert_eq!(session, SESSION);
        self.record(Call::Complete(event.metadata.get("is_failure").cloned()));
        result(self.effect(Fault::Complete))
    }

    fn begin_shell_receipt<'a>(
        &'a self,
        _: &'a HookEvent,
        session: Uuid,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        assert_eq!(session, SESSION);
        self.record(Call::Shell);
        result(self.effect(Fault::Shell))
    }
}

fn tool(name: &str) -> HookEvent {
    let mut event = event(HookEventType::BeforeTool);
    event.project_id = Some(PROJECT.into());
    event.cwd = Some(CWD.into());
    event.data.insert("tool_name".into(), json!(name));
    event
}

fn allow() -> HookResponse {
    HookResponse {
        decision: HookDecision::Allow,
        ..Default::default()
    }
}

fn block(reason: &str) -> HookResponse {
    HookResponse {
        decision: HookDecision::Block,
        reason: Some(reason.into()),
        ..Default::default()
    }
}

async fn check(
    mut event: HookEvent,
    ports: Ports,
    expected: Result<HookResponse, HandlerError>,
    trace: &[Call],
) {
    let actual = before_tool(&mut event, &ports).await;
    assert_eq!(actual, expected);
    if let (Ok(actual), Ok(expected)) = (&actual, &expected) {
        assert_eq!(actual.context_parts, expected.context_parts);
    }
    assert_eq!(ports.calls.lock().unwrap().as_slice(), trace);
}

fn ordinary_trace(name: &str) -> Vec<Call> {
    vec![
        Call::Admission,
        Call::Turn(BeforeToolTurn::Start),
        Call::Progress(name.into(), json!({})),
        Call::Binding,
        Call::Reserve,
    ]
}

fn git_tool() -> HookEvent {
    let mut event = tool("Bash");
    event.data.insert(
        "canonical_git_operation_roots".into(),
        json!([CWD, 7, "/fixture/other"]),
    );
    event.lifecycle.request_id = Some("native-execution".into());
    event
}

#[tokio::test]
async fn before_tool_blocks_unproved_shell_before_any_effect() {
    const PREFIX: &str = "Shell command blocked before execution: Gobby cannot prove its working directory and the command is not proven read-only. ";
    const HUB: &str = "Retry with one exec_command per functions.exec cell: a single call whose cmd and absolute workdir are literal strings in that cell's source; do not use load() or a variable for workdir.";
    const NODE: &str = "On this node, retry with a command beginning cd '/absolute/task/worktree' && followed by one command, with no additional directory changes or subshells.";
    for (node_origin, detail, retry) in
        [(false, Some("ambiguous workdir"), HUB), (true, None, NODE)]
    {
        let mut ports = Ports::bound();
        ports.admission.node_origin = node_origin;
        ports.admission.shell_cwd = ShellCwdProof::Unproven {
            read_only: false,
            detail: detail.map(str::to_owned),
        };
        let detail = detail.map_or_else(String::new, |detail| format!("{detail}. "));
        let mut event = tool("Bash");
        event
            .metadata
            .insert("_native_shell_read_only".into(), json!(true));
        check(
            event,
            ports,
            Ok(block(&format!("{PREFIX}{detail}{retry}"))),
            &[Call::Admission],
        )
        .await;
    }
}

#[tokio::test]
async fn before_tool_read_only_exception_skips_shell_receipt() {
    let mut ports = Ports::bound();
    ports.admission.shell_cwd = ShellCwdProof::Unproven {
        read_only: true,
        detail: None,
    };
    check(tool("Bash"), ports, Ok(allow()), &ordinary_trace("Bash")).await;
}

#[tokio::test]
async fn before_tool_project_fallback_and_unbound_event() {
    let mut event = tool("Read");
    event.project_id = None;
    event.data.remove("tool_name");
    event
        .metadata
        .insert("_platform_session_id".into(), json!(SESSION));
    let trace = [Call::Admission, Call::Project(Some(CWD.into()))];
    check(event.clone(), Ports::default(), Ok(allow()), &trace).await;
    check(
        event,
        Ports::default().fault(Fault::Project),
        Err(effect_error(Fault::Project)),
        &trace,
    )
    .await;
}

#[tokio::test]
async fn before_tool_turn_wait_and_grok_binding_order() {
    for turn_fault in [false, true] {
        let mut ports = Ports::bound();
        ports.admission.grok_subagent_bound = true;
        if turn_fault {
            ports = ports.fault(Fault::Turn);
        }
        let mut event = tool("Read");
        event.source = SessionSource::Grok;
        event.lifecycle.wait_kind = Some(WaitKind::Approval);
        event.lifecycle.wait_token = Some("fixture-wait".into());
        let mut trace = ordinary_trace("Read");
        trace.splice(
            1..2,
            [
                Call::Grok,
                Call::Turn(BeforeToolTurn::EnterWait(WaitKind::Approval)),
            ],
        );
        check(event, ports, Ok(allow()), &trace).await;
    }
    let mut ports = Ports::bound().fault(Fault::Grok);
    ports.admission.grok_subagent_bound = true;
    let mut event = tool("Read");
    event.source = SessionSource::Grok;
    check(
        event,
        ports,
        Err(effect_error(Fault::Grok)),
        &[Call::Admission, Call::Grok],
    )
    .await;
}

#[tokio::test]
async fn before_tool_managed_codex_wrapper_refusal_finishes_turn() {
    let mut event = tool("functions.exec");
    event.source = SessionSource::Codex;
    event.data.insert(
        "arguments".into(),
        json!("await tools.exec_command({cmd: input})"),
    );
    let refusal = "functions.exec shell wrapper command must be one statically attributable literal exec_command call";
    let trace = [
        Call::Admission,
        Call::Turn(BeforeToolTurn::Start),
        Call::Turn(BeforeToolTurn::Finish),
    ];
    check(event.clone(), Ports::bound(), Ok(block(refusal)), &trace).await;
    let mut native = Ports::bound();
    native.admission.native_pre_tool_use = true;
    check(
        event.clone(),
        native,
        Ok(allow()),
        &ordinary_trace("functions.exec"),
    )
    .await;
    event.source = SessionSource::Claude;
    check(
        event,
        Ports::bound(),
        Ok(allow()),
        &ordinary_trace("functions.exec"),
    )
    .await;
}

#[tokio::test]
async fn before_tool_wrapper_arguments_fall_back_to_input() {
    let mut event = tool("exec");
    event.source = SessionSource::Codex;
    event.data.insert(
        "tool_input".into(),
        json!({"arguments": "await tools.exec_command({cmd: input})"}),
    );
    check(event.clone(), Ports::bound(),
        Ok(block("functions.exec shell wrapper command must be one statically attributable literal exec_command call")),
        &[Call::Admission, Call::Turn(BeforeToolTurn::Start), Call::Turn(BeforeToolTurn::Finish)]
    ).await;
    event.data.insert(
        "arguments".into(),
        json!(r#"text(await tools.exec_command({cmd: "echo one"}))"#),
    );
    let input = event.data["tool_input"].clone();
    let mut trace = ordinary_trace("exec");
    trace[2] = Call::Progress("exec".into(), input);
    check(event, Ports::bound(), Ok(allow()), &trace).await;
}

#[tokio::test]
async fn before_tool_skill_interception_preserves_full_response_and_finish_order() {
    let mut event = tool("Skill");
    event.project_id = Some("foreign-payload-project".into());
    let input = json!({"skill": "fixture", "args": "arg"})
        .as_object()
        .unwrap()
        .clone();
    event.data.insert("tool_input".into(), json!(input));
    let response = HookResponse {
        context: Some("fixture context".into()),
        context_parts: vec![("fixture".into(), "fixture context".into())],
        ..block("fixture skill")
    };
    for admitted in [true, false] {
        let mut ports = Ports {
            skill: Some(response.clone()),
            ..Ports::bound()
        };
        let mut trace = vec![
            Call::Admission,
            Call::Turn(BeforeToolTurn::Start),
            Call::Skill(input.clone(), Some(PROJECT.into()), Some(SESSION)),
            Call::Turn(BeforeToolTurn::Finish),
        ];
        if !admitted {
            ports.admission.project_id = None;
            trace.insert(1, Call::Project(Some(CWD.into())));
        }
        check(event.clone(), ports, Ok(response.clone()), &trace).await;
    }
}

#[tokio::test]
async fn before_tool_skill_routes_native_or_short_circuits_on_resolution_fault() {
    for (fault, expected, continue_effects) in [
        (None, Ok(allow()), true),
        (Some(Fault::SkillUnavailable), Ok(allow()), false),
        (
            Some(Fault::SkillUnexpected),
            Err(effect_error(Fault::SkillUnexpected)),
            false,
        ),
    ] {
        let mut ports = Ports::bound();
        if let Some(fault) = fault {
            ports = ports.fault(fault);
        }
        let mut trace = ordinary_trace("Skill");
        trace.insert(
            2,
            Call::Skill(Map::new(), Some(PROJECT.into()), Some(SESSION)),
        );
        if !continue_effects {
            trace.truncate(3);
        }
        check(tool("Skill"), ports, expected, &trace).await;
    }
    let mut refused = ordinary_trace("Skill");
    refused.truncate(2);
    refused.extend([
        Call::Skill(Map::new(), Some(PROJECT.into()), Some(SESSION)),
        Call::Turn(BeforeToolTurn::Finish),
    ]);
    check(
        tool("Skill"),
        Ports::bound().fault(Fault::SkillUnreadable),
        Err(HandlerError::SeamUnavailable {
            message: "installed skills unreadable".into(),
        }),
        &refused,
    )
    .await;
    let ports = Ports {
        skill: Some(allow()),
        ..Ports::bound()
    };
    check(
        tool("Skill"),
        ports,
        Ok(allow()),
        &[
            Call::Admission,
            Call::Turn(BeforeToolTurn::Start),
            Call::Skill(Map::new(), Some(PROJECT.into()), Some(SESSION)),
        ],
    )
    .await;
}

#[tokio::test]
async fn before_tool_progress_failure_is_nonfatal_and_storage_is_optional() {
    let event = tool("Read");
    check(
        event.clone(),
        Ports::bound().fault(Fault::Progress),
        Ok(allow()),
        &ordinary_trace("Read"),
    )
    .await;
    let mut ports = Ports::bound();
    ports.admission.has_ownership_store = false;
    check(
        event.clone(),
        ports,
        Ok(allow()),
        &ordinary_trace("Read")[..3],
    )
    .await;
    let mut ports = Ports::bound();
    ports.admission.has_progress_tracker = false;
    let mut trace = ordinary_trace("Read");
    trace.remove(2);
    check(event, ports, Ok(allow()), &trace).await;
}

#[tokio::test]
async fn before_tool_git_owns_admitted_roots_before_shell_receipt() {
    for (outer, expected_execution) in [
        (None, "native-execution"),
        (Some("wrapper-execution"), "wrapper-execution"),
    ] {
        let mut event = git_tool();
        if let Some(outer) = outer {
            event
                .data
                .insert("verification_execution_id".into(), json!(outer));
        }
        let mut trace = ordinary_trace("Bash");
        trace.extend([
            Call::Git(
                expected_execution.into(),
                vec![CWD.into(), "/fixture/other".into()],
            ),
            Call::Shell,
        ]);
        let ports = Ports::bound().with_git(Some(expected_execution));
        check(event, ports, Ok(allow()), &trace).await;
    }
}

#[tokio::test]
async fn before_tool_git_requires_a_durable_execution_id_before_binding() {
    let mut event = git_tool();
    event.lifecycle.request_id = None;
    event
        .data
        .insert("verification_execution_id".into(), json!("untrusted-claim"));
    check(
        event,
        Ports::bound().with_git(None),
        Ok(block("Git operation ownership preflight failed: Git operation blocked: a durable tool execution ID is required. Retry through a tool call that provides its execution ID.")),
        &[Call::Admission, Call::Turn(BeforeToolTurn::Start), Call::Progress("Bash".into(), json!({})), Call::Release, Call::Turn(BeforeToolTurn::Finish)],
    ).await;
}

#[tokio::test]
async fn before_tool_git_faults_cancel_release_complete_and_finish_in_order() {
    for (fault, reason) in [
        (
            Fault::GitFalse,
            "Git operation ownership preflight failed: Git operation blocked: Gobby could not establish operation ownership. Retry after the repository and daemon are available.",
        ),
        (
            Fault::GitRefused,
            "Git operation ownership preflight failed: Fixture ownership refusal",
        ),
        (
            Fault::GitUnexpected,
            "Git operation blocked: operation ownership preflight failed. Retry after the repository and daemon are available.",
        ),
    ] {
        let ports = Ports::bound()
            .with_git(Some("native-execution"))
            .fault(fault)
            .fault(Fault::Cancel)
            .fault(Fault::Release)
            .fault(Fault::Complete);
        let mut trace = ordinary_trace("Bash");
        trace.extend([
            Call::Git(
                "native-execution".into(),
                vec![CWD.into(), "/fixture/other".into()],
            ),
            Call::Cancel("native-execution".into()),
            Call::Release,
            Call::Complete(Some(json!(true))),
            Call::Turn(BeforeToolTurn::Finish),
        ]);
        check(git_tool(), ports, Ok(block(reason)), &trace).await;
    }
}

#[tokio::test]
async fn before_tool_git_binding_fault_cancels_without_completing_unstarted_binding() {
    let mut trace = ordinary_trace("Bash");
    trace.pop();
    trace.extend([
        Call::Cancel("native-execution".into()),
        Call::Release,
        Call::Turn(BeforeToolTurn::Finish),
    ]);
    check(
        git_tool(),
        Ports::bound()
            .with_git(Some("native-execution"))
            .fault(Fault::BindingRefused),
        Ok(block(
            "Git operation ownership preflight failed: Fixture ownership refusal",
        )),
        &trace,
    )
    .await;
}

#[tokio::test]
async fn before_tool_non_git_ownership_refusal_and_unexpected_faults() {
    let mut trace = ordinary_trace("Edit");
    trace.pop();
    let mut refused = trace.clone();
    refused.extend([Call::Release, Call::Turn(BeforeToolTurn::Finish)]);
    check(
        tool("Edit"),
        Ports::bound().fault(Fault::BindingRefused),
        Ok(block(OWNERSHIP_REFUSAL)),
        &refused,
    )
    .await;
    check(
        tool("Edit"),
        Ports::bound().fault(Fault::BindingUnexpected),
        Err(effect_error(Fault::BindingUnexpected)),
        &refused,
    )
    .await;

    let mut refused = ordinary_trace("Edit");
    refused.extend([
        Call::Release,
        Call::Complete(Some(json!(true))),
        Call::Turn(BeforeToolTurn::Finish),
    ]);
    check(
        tool("Edit"),
        Ports::bound().fault(Fault::EditUnexpected),
        Err(effect_error(Fault::EditUnexpected)),
        &refused,
    )
    .await;
    for cleanup in [Fault::Release, Fault::Complete] {
        check(
            tool("Edit"),
            Ports::bound().fault(Fault::EditRefused).fault(cleanup),
            Ok(block(OWNERSHIP_REFUSAL)),
            &refused,
        )
        .await;
    }
}

#[tokio::test]
async fn before_tool_shell_receipt_requires_a_proven_mutating_shell() {
    let mut event = tool("Bash");
    event.data.insert("canonical_read_only".into(), json!(true));
    let mut read_only = Ports::bound();
    read_only.admission.canonical_read_only = true;
    check(
        event.clone(),
        read_only,
        Ok(allow()),
        &ordinary_trace("Bash"),
    )
    .await;

    let mut trace = ordinary_trace("Bash");
    trace.push(Call::Shell);
    check(event, Ports::bound(), Ok(allow()), &trace).await;
    check(
        tool("Bash"),
        Ports::bound().fault(Fault::Shell),
        Ok(allow()),
        &trace,
    )
    .await;
}

const SECRET: &str = "private-fixture-text";

/// The failure left one line with its session and `reason`. Best-effort steps keep their own.
fn assert_logged_once(lines: &[String], reason: &str) {
    let failures: Vec<_> = lines
        .iter()
        .filter(|line| !line.contains("BeforeTool effect failed"))
        .collect();
    assert_eq!(failures.len(), 1, "{reason}: {lines:?}");
    for part in [
        "WARN",
        &format!("session_id={SESSION}"),
        &format!("reason={reason}"),
    ] {
        assert!(failures[0].contains(part), "{part}: {lines:?}");
    }
    assert!(
        !lines.iter().any(|line| line.contains(SECRET)),
        "{reason}: {lines:?}"
    );
}

#[tokio::test]
async fn before_tool_skill_failures_log_their_reason_once_without_the_input() {
    let mut listed = tool("Skill");
    listed.data.insert("tool_input".into(), json!([SECRET]));
    let mut unreadable = tool("Skill");
    unreadable
        .data
        .insert("tool_input".into(), json!({"skill": SECRET}));
    for (mut event, ports, reason) in [
        (listed, Ports::bound(), "skill input not an object"),
        (
            unreadable,
            Ports::bound().fault(Fault::SkillUnreadable),
            "installed skills unreadable",
        ),
    ] {
        let (answer, lines) = logged(before_tool(&mut event, &ports)).await;
        assert!(answer.is_err(), "{reason}: {answer:?}");
        assert_logged_once(&lines, reason);
    }
}

#[tokio::test]
async fn before_tool_steps_past_the_cutoff_log_it_once_without_the_input() -> anyhow::Result<()> {
    // Nothing listens there: the capture only carries the cutoff.
    let pool = Pool::build(
        "postgresql://nobody@127.0.0.1:1/none",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-tool-cutoff-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?;
    let mut without_project = Ports::bound();
    without_project.admission.project_id = None;
    let ownership = "ownership preparation cutoff passed";
    for (name, ports, reason) in [
        ("Read", without_project, "cutoff passed"),
        ("Skill", Ports::bound(), "cutoff passed"),
        ("Edit", Ports::bound(), ownership),
    ] {
        let mut event = tool(name);
        event
            .data
            .insert("tool_input".into(), json!({"file_path": SECRET}));
        let (answer, lines) = logged(
            pool.capture_fence()
                .with_cutoff(tokio::time::Instant::now(), Duration::from_secs(1))
                .scope(before_tool(&mut event, &ports)),
        )
        .await;
        assert!(
            matches!(answer, Err(HandlerError::SeamUnavailable { .. })),
            "{name}: {answer:?}"
        );
        assert_logged_once(&lines, reason);
        // Only the ownership preparation reports how long it ran.
        assert_eq!(
            lines.iter().any(|line| line.contains("elapsed_ms=")),
            reason == ownership,
            "{name}: {lines:?}"
        );
    }
    Ok(())
}

const HANDLER_CASES: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/pipeline/cases/handlers.json"
));
const FAILURE_CASES: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/pipeline/cases/failures.json"
));
const GROK_CASES: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/adapters/cases/grok.json"
));

fn recorded_case(corpus: &str, id: &str) -> Value {
    let corpus: Value = serde_json::from_str(corpus).expect("recorded corpus");
    corpus["cases"]
        .as_array()
        .expect("recorded cases")
        .iter()
        .find(|case| case["id"] == id)
        .expect("recorded case ID")
        .clone()
}

async fn check_claude_body(corpus: &str, id: &str) {
    let case = recorded_case(corpus, id);
    assert_eq!(case["event_type"], "before_tool");
    let recorded_progress = case["expect"]["collaborator_calls"]
        .as_array()
        .expect("recorded collaborators")
        .iter()
        .find(|call| call["method"] == "record_tool_start")
        .expect("the logged Python case reached the handler body");
    let mut ports = if recorded_progress["outcome"] == "failed" {
        Ports::bound().fault(Fault::Progress)
    } else {
        Ports::bound()
    };
    ports.admission.canonical_read_only = true;

    // The body receives translated input. Response metadata, webhook results,
    // and broadcast failures belong to the surrounding dispatch.
    let payload = &case["payload"];
    let input = payload["tool_input"].clone();
    assert_eq!(input["command"], "git status --short");
    let mut event = tool(payload["tool_name"].as_str().expect("recorded tool"));
    event.session_id = payload["session_id"]
        .as_str()
        .expect("recorded session")
        .into();
    event.data.insert("canonical_read_only".into(), json!(true));
    event.data.insert("tool_input".into(), input.clone());
    let mut trace = ordinary_trace("Bash");
    trace[2] = Call::Progress("Bash".into(), input);
    check(event, ports, Ok(allow()), &trace).await;
}

#[tokio::test]
async fn before_tool_replays_claude_pre_tool_use() {
    check_claude_body(HANDLER_CASES, "claude-pre-tool-use").await;
}

#[tokio::test]
async fn before_tool_replays_progress_tracker_fault() {
    check_claude_body(FAILURE_CASES, "failing-progress-tracker").await;
}

#[tokio::test]
async fn before_tool_replays_session_manager_fault() {
    check_claude_body(FAILURE_CASES, "failing-session-manager").await;
}

#[tokio::test]
async fn before_tool_replays_webhook_dispatcher_fault() {
    check_claude_body(FAILURE_CASES, "failing-webhook-dispatcher").await;
}

#[tokio::test]
async fn before_tool_replays_broadcaster_fault() {
    check_claude_body(FAILURE_CASES, "failing-broadcaster").await;
}

#[tokio::test]
async fn before_tool_replays_grok_after_startup_materialization() {
    let case = recorded_case(GROK_CASES, "grok-in-pre_tool_use");
    let translated = &case["expect"]["event"];
    let data = translated["data"]
        .as_object()
        .expect("recorded translated data");
    let mut event = tool(data["tool_name"].as_str().expect("recorded tool"));
    event.source = SessionSource::Grok;
    event.data.clone_from(data);
    event.lifecycle.request_id = translated["request_id"].as_str().map(str::to_owned);
    let mut trace = ordinary_trace("Bash");
    trace[2] = Call::Progress("Bash".into(), data["tool_input"].clone());
    trace.push(Call::Shell);
    check(event, Ports::bound(), Ok(allow()), &trace).await;
}
