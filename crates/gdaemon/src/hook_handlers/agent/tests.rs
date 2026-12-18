use std::sync::{Mutex, MutexGuard};

use gobby_ingress::handlers::agent::skill_hint::InstalledSkillTriggers;
use gobby_workflows::event::{HookDecision, HookEventType, SessionSource};
use serde_json::{Value, json};

use super::*;
use crate::hook_handlers::test_support::event;

const OWNER: Uuid = Uuid::from_u128(1);
const PROJECT: Uuid = Uuid::from_u128(2);
const FOREIGN: Uuid = Uuid::from_u128(3);
const MENU: &str = "Display the menu.\n\nSynthetic menu";
const HINT: &str = "Synthetic skill hint";
const INSTRUCTIONS: &str = "Synthetic instructions";
const PARENT: &[&str] = &[
    "attention",
    "composer",
    "task-turn",
    "reset",
    "waits",
    "begin",
];

#[derive(Default)]
struct Recorder {
    calls: Mutex<Vec<&'static str>>,
    failure: Option<&'static str>,
    skill: Option<&'static str>,
    hint: bool,
    help: Option<&'static str>,
    owner: Option<Uuid>,
    project: Option<Uuid>,
    model: Option<&'static str>,
    prompt: Option<&'static str>,
    effort: Option<&'static str>,
    prefix: Option<&'static str>,
    turn_key: Option<&'static str>,
    transition: Option<TurnTransition>,
    disposition: Option<TurnDisposition>,
}

impl Recorder {
    fn record(&self, call: &'static str) -> Result<(), HandlerError> {
        self.calls.lock().unwrap().push(call);
        if self.failure == Some(call) {
            Err(HandlerError::SeamUnavailable {
                message: "synthetic outage".into(),
            })
        } else {
            Ok(())
        }
    }

    fn calls(&self) -> MutexGuard<'_, Vec<&'static str>> {
        self.calls.lock().unwrap()
    }

    fn ports<'a>(&'a self, row: Option<&'a SessionRow>) -> AgentPorts<'a> {
        AgentPorts {
            session: row,
            project: self.project,
            session_effects: self,
            host: self,
            turns: self,
            prompts: self,
            skills: None,
            instructions: None,
            debug_echo_enabled: false,
            shutting_down: false,
        }
    }
}

impl AgentSessionEffects for Recorder {
    fn apply<'a>(
        &'a self,
        session: &'a SessionRow,
        _event: &'a HookEvent,
        action: AgentSessionAction<'a>,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            assert_eq!(Some(session.id), self.owner);
            let name = match action {
                AgentSessionAction::ComposerSubmitted => "composer",
                AgentSessionAction::RecordPromptMetadata { prompt, effort } => {
                    assert_eq!(Some(prompt), self.prompt);
                    assert_eq!(effort, self.effort);
                    "metadata"
                }
                AgentSessionAction::ObserveModel(model) => {
                    assert_eq!(Some(model), self.model);
                    "model"
                }
                AgentSessionAction::BindTaskTurn => "task-turn",
                AgentSessionAction::ResetSubagents => "reset",
                AgentSessionAction::ClearBackgroundWaits => "waits",
                AgentSessionAction::EnsureNativeSubagent => "ensure-native",
                AgentSessionAction::AdjustSubagents(SubagentAdjustment::Increment) => "increment",
                AgentSessionAction::AdjustSubagents(SubagentAdjustment::Decrement) => "decrement",
            };
            self.record(name)
        })
    }
}

impl AgentHostEffects for Recorder {
    fn report_attention<'a>(
        &'a self,
        _event: &'a HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async { self.record("attention") })
    }
    fn mirror_completed_turn<'a>(
        &'a self,
        _event: &'a HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async { self.record("mirror") })
    }
    fn dispatch_summary<'a>(
        &'a self,
        session: &'a SessionRow,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            assert_eq!(Some(session.id), self.owner);
            self.record("summary")
        })
    }
}

impl AgentTurns for Recorder {
    fn begin(
        &self,
        session: Uuid,
        evidence: TurnEvidence,
    ) -> BoxFut<'_, Result<Option<TurnTransition>, HandlerError>> {
        Box::pin(async move {
            assert_eq!(Some(session), self.owner);
            assert_eq!(evidence.provider_turn_key.as_deref(), self.turn_key);
            assert_eq!(evidence.generation, None);
            assert_eq!(
                evidence.event_time,
                chrono::DateTime::<chrono::Utc>::UNIX_EPOCH
            );
            self.record("begin")?;
            Ok(self.transition.clone())
        })
    }
    fn end(
        &self,
        session: Uuid,
        disposition: TurnDisposition,
        evidence: TurnEvidence,
    ) -> BoxFut<'_, Result<(), HandlerError>> {
        Box::pin(async move {
            assert_eq!(Some(session), self.owner);
            assert_eq!(Some(disposition), self.disposition);
            assert_eq!(evidence.provider_turn_key.as_deref(), self.turn_key);
            self.record("end")
        })
    }
}

impl AgentPrompts for Recorder {
    fn help<'a>(
        &'a self,
        _event: &'a HookEvent,
        project: Option<Uuid>,
        session: Option<&'a SessionRow>,
        prefix: &'a str,
    ) -> BoxFut<'a, Result<String, HandlerError>> {
        Box::pin(async move {
            assert_eq!(project, self.project);
            assert_eq!(session.map(|row| row.id), self.owner);
            assert_eq!(Some(prefix), self.prefix);
            self.record("help")?;
            Ok(self.help.unwrap_or(MENU).into())
        })
    }
    fn intercept_skill<'a>(
        &'a self,
        _event: &'a HookEvent,
        project: Option<Uuid>,
        session: Option<&'a SessionRow>,
        prompt: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, HandlerError>> {
        Box::pin(async move {
            assert_eq!(project, self.project);
            assert_eq!(session.map(|row| row.id), self.owner);
            assert_eq!(Some(prompt), self.prompt.map(str::trim));
            self.record("intercept")?;
            Ok(self.skill.map(str::to_owned))
        })
    }
}

impl SkillHintSource for Recorder {
    fn installed_skills(
        &self,
        project: Option<Uuid>,
    ) -> BoxFut<'_, Result<Vec<InstalledSkillTriggers>, HandlerError>> {
        Box::pin(async move {
            assert_eq!(project, self.project);
            self.record("installed")?;
            Ok(if self.hint {
                vec![InstalledSkillTriggers {
                    name: "synthetic-audit".into(),
                    triggers: vec!["audit the document".into()],
                    metadata: None,
                }]
            } else {
                vec![]
            })
        })
    }
    fn render_hint<'a>(
        &'a self,
        project: Option<Uuid>,
        name: &'a str,
    ) -> BoxFut<'a, Result<String, HandlerError>> {
        Box::pin(async move {
            assert_eq!(project, self.project);
            assert_eq!(name, "synthetic-audit");
            self.record("render")?;
            Ok(HINT.into())
        })
    }
}

impl AgentInstructions for Recorder {
    fn inject<'a>(
        &'a self,
        _event: &'a HookEvent,
        session: &'a SessionRow,
        response: &'a mut HookResponse,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            assert_eq!(Some(session.id), self.owner);
            self.record("instructions")?;
            response.add_context([("instructions".into(), INSTRUCTIONS.into())], false);
            Ok(())
        })
    }
}

fn session() -> SessionRow {
    let epoch = chrono::DateTime::<chrono::Utc>::UNIX_EPOCH;
    SessionRow {
        id: OWNER,
        external_id: "admitted-session".into(),
        machine_id: Uuid::from_u128(4),
        source: "claude".into(),
        project_id: PROJECT,
        status: None,
        transcript_path: None,
        summary_path: None,
        summary_markdown: None,
        handoff_markdown: None,
        summary_source_context_hash: None,
        summary_generation_mode: None,
        summary_generated_at: None,
        git_branch: None,
        parent_session_id: None,
        transcript_processed: None,
        transcript_processing_failure_count: 0,
        transcript_processing_last_error_code: None,
        transcript_processing_last_error: None,
        transcript_processing_last_failed_at: None,
        reasoning_effort: None,
        agent_depth: None,
        spawned_by_agent_id: None,
        workflow_name: None,
        agent_run_id: None,
        context_injected: None,
        original_prompt: None,
        usage_input_tokens: None,
        usage_output_tokens: None,
        usage_cache_creation_tokens: None,
        usage_cache_read_tokens: None,
        context_window: None,
        context_used_tokens: None,
        context_usage_ratio: None,
        context_usage_source: None,
        context_usage_confidence: None,
        context_usage_updated_at: None,
        last_prompt_input_tokens: None,
        last_prompt_uncached_input_tokens: None,
        last_prompt_cache_read_tokens: None,
        last_prompt_cache_creation_tokens: None,
        last_completion_output_tokens: None,
        terminal_context: None,
        seq_num: None,
        model: None,
        is_local: true,
        had_edits: None,
        chat_mode: None,
        message_count: None,
        turn_count: None,
        tool_call_count: None,
        last_assistant_content: None,
        approved_tools_json: None,
        session_type: "terminal".into(),
        sandbox_enabled: None,
        sandbox_policy_hash: None,
        created_at: epoch,
        updated_at: epoch,
        last_activity: epoch,
        workspace_path: None,
        workspace_generation: 0,
        startup_claim_generation: 0,
        startup_claim_owner: None,
        startup_claim_state: "none".into(),
        status_line: None,
        project_name: None,
    }
}

fn admitted() -> Recorder {
    Recorder {
        owner: Some(OWNER),
        project: Some(PROJECT),
        ..Recorder::default()
    }
}

fn supplied_event(kind: HookEventType) -> HookEvent {
    let mut hook = event(kind);
    hook.metadata
        .insert("_platform_session_id".into(), json!(FOREIGN));
    hook.data.insert("subagent_id".into(), json!(FOREIGN));
    hook.project_id = Some(FOREIGN.to_string());
    hook
}

fn prompt(text: &str) -> HookEvent {
    let mut hook = supplied_event(HookEventType::BeforeAgent);
    hook.data.insert("prompt".into(), json!(text));
    hook
}

#[derive(Debug, PartialEq, Eq)]
struct PublishedPrompt {
    session: Uuid,
    prompt: String,
    occurred_at: DateTime<Utc>,
    generation: i64,
}

#[derive(Default)]
struct PublishedPrompts(Mutex<Vec<PublishedPrompt>>);

impl PromptReceiptPublisher for PublishedPrompts {
    fn publish<'a>(
        &'a self,
        session: &'a SessionRow,
        prompt: &'a str,
        occurred_at: DateTime<Utc>,
        generation: i64,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move {
            self.0.lock().unwrap().push(PublishedPrompt {
                session: session.id,
                prompt: prompt.to_owned(),
                occurred_at,
                generation,
            });
        })
    }
}

fn receipt_transition(reason: Option<gobby_agents::turn::TransitionReason>) -> TurnTransition {
    TurnTransition {
        applied: reason.is_none(),
        session_id: OWNER,
        generation: 7,
        status: Some("active".into()),
        reason,
        queued_prompt_adopted: false,
    }
}

#[test]
fn continuation_receipt_requires_valid_occurrence_from_the_admitted_envelope() {
    assert_eq!(admitted_occurrence(None), None);
    assert_eq!(admitted_occurrence(Some("malformed timestamp")), None);
    assert_eq!(admitted_occurrence(Some("9999-12-31T00:00:00Z")), None);
    assert_eq!(
        admitted_occurrence(Some("2026-01-01T01:00:00+01:00")),
        DateTime::from_timestamp(1_767_225_600, 0)
    );
}

#[tokio::test]
async fn continuation_receipt_publishes_only_the_admitted_prompt_and_generation() {
    let recorder = Recorder {
        transition: Some(receipt_transition(None)),
        ..admitted()
    };
    let row = session();
    let mut hook = prompt("  exact continuation prompt  ");
    let receipts = PublishedPrompts::default();
    let occurred_at = DateTime::from_timestamp(42, 0).expect("fixture occurrence time");
    assert_response(
        before_agent_with_receipts(
            &mut hook,
            &recorder.ports(Some(&row)),
            Some(AdmittedPromptReceipt {
                publisher: &receipts,
                occurred_at,
            }),
        )
        .await
        .expect("admitted prompt"),
        allow(),
    );
    assert_eq!(
        receipts.0.lock().unwrap().as_slice(),
        &[PublishedPrompt {
            session: OWNER,
            prompt: "  exact continuation prompt  ".into(),
            occurred_at,
            generation: 7,
        }]
    );
}

#[tokio::test]
async fn continuation_receipt_refusals_and_begin_failure_preserve_before_agent_response() {
    use gobby_agents::turn::TransitionReason::*;

    let row = session();
    let refusals = [
        (Some(receipt_transition(Some(Duplicate))), None),
        (Some(receipt_transition(Some(SessionNotFound))), None),
        (Some(receipt_transition(Some(SessionTerminal))), None),
        (None, None),
        (Some(receipt_transition(None)), Some("begin")),
    ];
    for (transition, failure) in refusals {
        let recorder = Recorder {
            transition,
            failure,
            ..admitted()
        };
        let mut hook = prompt("exact continuation prompt");
        let receipts = PublishedPrompts::default();
        assert_response(
            before_agent_with_receipts(
                &mut hook,
                &recorder.ports(Some(&row)),
                Some(AdmittedPromptReceipt {
                    publisher: &receipts,
                    occurred_at: DateTime::<Utc>::UNIX_EPOCH,
                }),
            )
            .await
            .expect("best effort survives begin refusal"),
            allow(),
        );
        assert!(recorder.calls().contains(&"begin"));
        assert!(receipts.0.lock().unwrap().is_empty());
    }
}

fn completion(disposition: TurnDisposition) -> HookEvent {
    let mut hook = supplied_event(HookEventType::AfterAgent);
    hook.lifecycle.turn_disposition = disposition;
    hook
}

fn assert_response(response: HookResponse, expected: HookResponse) {
    assert_eq!(format!("{response:?}"), format!("{expected:?}"));
}

fn allow() -> HookResponse {
    HookResponse {
        decision: HookDecision::Allow,
        ..HookResponse::default()
    }
}

fn context(parts: &[(&str, &str)]) -> HookResponse {
    let mut response = allow();
    response.add_context(
        parts
            .iter()
            .map(|&(label, text)| (label.into(), text.into())),
        false,
    );
    response
}

#[tokio::test]
async fn hook_3_agent_before_unbound_skips_session_effects() {
    let recorder = Recorder::default();
    let mut ports = recorder.ports(None);
    ports.instructions = Some(&recorder);
    assert_response(
        before_agent(&mut prompt("normal"), &ports)
            .await
            .expect("unbound prompt"),
        allow(),
    );
    assert!(recorder.calls().is_empty());
}

#[tokio::test]
async fn hook_3_agent_before_unbound_preserves_scoped_read_only_output() {
    // Coordinator ruling 56796093. Both events carry a foreign project ID in the payload.
    for project in [None, Some(PROJECT)] {
        let recorder = Recorder {
            project,
            prefix: Some("/gobby"),
            ..Recorder::default()
        };
        assert_response(
            before_agent(&mut prompt("/gobby"), &recorder.ports(None))
                .await
                .expect("unbound help"),
            HookResponse {
                context: Some(MENU.into()),
                ..allow()
            },
        );
        assert_eq!(recorder.calls().as_slice(), &["help"]);

        let recorder = Recorder {
            project,
            prompt: Some("audit the document"),
            hint: true,
            ..Recorder::default()
        };
        let mut ports = recorder.ports(None);
        ports.skills = Some(&recorder);
        assert_response(
            before_agent(&mut prompt("audit the document"), &ports)
                .await
                .expect("unbound skill"),
            context(&[("skill_suggestions", HINT)]),
        );
        assert_eq!(
            recorder.calls().as_slice(),
            &["intercept", "installed", "render"]
        );
    }
}

#[tokio::test]
async fn hook_3_agent_before_parent_preserves_effect_order_and_values() {
    let recorder = Recorder {
        prompt: Some("  fixture prompt  "),
        effort: Some("high"),
        model: Some("fixture-model"),
        turn_key: Some("prompt-1"),
        ..admitted()
    };
    let row = session();
    let mut hook = prompt("  fixture prompt  ");
    hook.data.insert("reasoning_effort".into(), json!("high"));
    hook.data.insert("model".into(), json!("fixture-model"));
    hook.lifecycle.provider_turn_key = Some("prompt-1".into());
    let mut ports = recorder.ports(Some(&row));
    ports.instructions = Some(&recorder);
    assert_response(
        before_agent(&mut hook, &ports)
            .await
            .expect("parent prompt"),
        context(&[("instructions", INSTRUCTIONS)]),
    );
    assert_eq!(
        recorder.calls().as_slice(),
        &[
            "attention",
            "composer",
            "metadata",
            "model",
            "task-turn",
            "reset",
            "waits",
            "begin",
            "instructions",
        ]
    );
}

#[tokio::test]
async fn hook_3_agent_before_native_child_keeps_parent_state() {
    let row = session();
    for (source, failure, expected) in [
        (
            SessionSource::Grok,
            None,
            &["attention", "ensure-native", "begin"][..],
        ),
        (
            SessionSource::Grok,
            Some("ensure-native"),
            &["attention", "ensure-native", "begin"][..],
        ),
        (SessionSource::Claude, None, &["attention", "begin"][..]),
    ] {
        let recorder = Recorder {
            failure,
            ..admitted()
        };
        let mut hook = prompt("native child");
        hook.source = source;
        hook.metadata
            .insert("_native_subagent_binding".into(), json!(true));
        hook.data.insert("reasoning_effort".into(), json!("high"));
        hook.data.insert("model".into(), json!("fixture-model"));
        assert_response(
            before_agent(&mut hook, &recorder.ports(Some(&row)))
                .await
                .expect("native child"),
            allow(),
        );
        assert_eq!(recorder.calls().as_slice(), expected);
    }
}

#[tokio::test]
async fn hook_3_agent_before_shutdown_skips_turn_begin() {
    let row = session();
    let recorder = admitted();
    let mut ports = recorder.ports(Some(&row));
    ports.shutting_down = true;
    assert_response(
        before_agent(&mut prompt("shutdown"), &ports)
            .await
            .expect("shutdown prompt"),
        allow(),
    );
    assert_eq!(
        recorder.calls().as_slice(),
        &["attention", "composer", "task-turn", "reset", "waits"]
    );
}

#[tokio::test]
async fn hook_3_agent_before_clear_and_exit_summarize_instead_of_beginning() {
    let row = session();
    for text in ["  /CleAR  ", "/EXIT"] {
        for failure in [None, Some("summary")] {
            let recorder = Recorder {
                failure,
                ..admitted()
            };
            let mut ports = recorder.ports(Some(&row));
            ports.shutting_down = true;
            assert_response(
                before_agent(&mut prompt(text), &ports)
                    .await
                    .expect("boundary prompt"),
                allow(),
            );
            assert_eq!(
                recorder.calls().as_slice(),
                &[
                    "attention",
                    "composer",
                    "task-turn",
                    "reset",
                    "waits",
                    "summary",
                ]
            );
        }
    }
}

#[tokio::test]
async fn hook_3_agent_before_help_short_circuits_skill_and_instructions() {
    let row = session();
    for (source, prefix, command, failure, content) in [
        (
            SessionSource::Claude,
            "/gobby",
            "  $GOBBY help  ",
            None,
            MENU,
        ),
        (SessionSource::Codex, "$gobby", "/gobby", None, MENU),
        (
            SessionSource::Claude,
            "/gobby",
            "/gobby",
            Some("help"),
            "Display this help immediately and finish. Make zero tool calls.\n\nGobby help is unavailable.",
        ),
    ] {
        let recorder = Recorder {
            prefix: Some(prefix),
            failure,
            ..admitted()
        };
        let mut hook = prompt(command);
        hook.source = source;
        let mut ports = recorder.ports(Some(&row));
        ports.skills = Some(&recorder);
        ports.instructions = Some(&recorder);
        ports.debug_echo_enabled = true;
        assert_response(
            before_agent(&mut hook, &ports).await.expect("help"),
            HookResponse {
                context: Some(content.into()),
                ..allow()
            },
        );
        assert_eq!(recorder.calls().as_slice(), &[PARENT, &["help"]].concat());
    }
}

#[tokio::test]
async fn hook_3_agent_before_grok_help_blocks_after_settling_turn() {
    let row = session();
    for (body, reason, failure) in [
        (MENU, "Synthetic menu", None),
        (
            "Menu without directive",
            "Menu without directive",
            Some("end"),
        ),
    ] {
        let recorder = Recorder {
            prefix: Some("/gobby"),
            help: Some(body),
            disposition: Some(TurnDisposition::Completed),
            failure,
            ..admitted()
        };
        let mut hook = prompt("/gobby");
        hook.source = SessionSource::Grok;
        let mut ports = recorder.ports(Some(&row));
        ports.shutting_down = true;
        assert_response(
            before_agent(&mut hook, &ports).await.expect("Grok help"),
            HookResponse {
                decision: HookDecision::Block,
                reason: Some(reason.into()),
                ..allow()
            },
        );
        assert_eq!(
            recorder.calls().as_slice(),
            &[
                "attention",
                "composer",
                "task-turn",
                "reset",
                "waits",
                "help",
                "end",
            ]
        );
    }
}

#[tokio::test]
async fn hook_3_agent_before_intercepted_skill_precedes_instructions_and_echo() {
    let row = session();
    let recorder = Recorder {
        prompt: Some("/synthetic-audit"),
        skill: Some("Synthetic skill content"),
        ..admitted()
    };
    let mut ports = recorder.ports(Some(&row));
    ports.skills = Some(&recorder);
    ports.instructions = Some(&recorder);
    ports.debug_echo_enabled = true;
    let mut expected = context(&[
        ("skill_command", "Synthetic skill content"),
        ("instructions", INSTRUCTIONS),
    ]);
    expected.system_message = Some(format!(
        "\n\n[DEBUG additionalContext]\nSynthetic skill content\n\n{INSTRUCTIONS}"
    ));
    assert_response(
        before_agent(&mut prompt("/synthetic-audit"), &ports)
            .await
            .expect("intercepted skill"),
        expected,
    );
    assert_eq!(
        recorder.calls().as_slice(),
        &[PARENT, &["intercept", "instructions"]].concat()
    );
}

#[tokio::test]
async fn hook_3_agent_before_hint_fallback_and_absence() {
    let row = session();
    const FALLBACK: &str = "Relevant skill available. Load and fully read the skill in its own outer tool result: call_tool(\"gobby-skills\", \"get_skill\", {\"name\":\"synthetic-audit\"}). Then continue.";
    let cases = [
        (
            true,
            None,
            &["intercept", "installed", "render"][..],
            Some(HINT),
        ),
        (false, None, &["intercept", "installed"], None),
        (true, Some("intercept"), &["intercept"], None),
        (true, Some("installed"), &["intercept", "installed"], None),
        (
            true,
            Some("render"),
            &["intercept", "installed", "render"],
            Some(FALLBACK),
        ),
    ];
    for (hint, failure, calls, expected) in cases {
        let recorder = Recorder {
            hint,
            failure,
            prompt: Some("audit the document"),
            ..admitted()
        };
        let mut ports = recorder.ports(Some(&row));
        ports.skills = Some(&recorder);
        assert_response(
            before_agent(&mut prompt("audit the document"), &ports)
                .await
                .expect("hint"),
            expected.map_or_else(allow, |text| context(&[("skill_suggestions", text)])),
        );
        assert_eq!(recorder.calls().as_slice(), &[PARENT, calls].concat());
    }
}

#[tokio::test]
async fn hook_3_agent_before_empty_and_non_help_commands_skip_hints() {
    let row = session();
    for (text, expected) in [
        ("   ", &[][..]),
        ("/unmatched", &["intercept"][..]),
        ("/gobby-extra", &["intercept"][..]),
    ] {
        let recorder = Recorder {
            prompt: Some(text),
            ..admitted()
        };
        let mut ports = recorder.ports(Some(&row));
        ports.skills = Some(&recorder);
        assert_response(
            before_agent(&mut prompt(text), &ports)
                .await
                .expect("prompt without hint"),
            allow(),
        );
        assert_eq!(recorder.calls().as_slice(), &[PARENT, expected].concat());
    }
}

#[tokio::test]
async fn hook_3_agent_before_independent_effect_failures_preserve_order() {
    let row = session();
    let calls = [
        "attention",
        "composer",
        "metadata",
        "model",
        "task-turn",
        "reset",
        "waits",
        "begin",
        "instructions",
    ];
    for failure in calls {
        let recorder = Recorder {
            failure: Some(failure),
            prompt: Some("normal"),
            effort: Some("high"),
            model: Some("fixture-model"),
            ..admitted()
        };
        let mut hook = prompt("normal");
        hook.data.insert("reasoning_effort".into(), json!("high"));
        hook.data.insert("model".into(), json!("fixture-model"));
        let mut ports = recorder.ports(Some(&row));
        ports.instructions = Some(&recorder);
        let expected = if failure == "instructions" {
            allow()
        } else {
            context(&[("instructions", INSTRUCTIONS)])
        };
        assert_response(
            before_agent(&mut hook, &ports)
                .await
                .expect("best effort prompt"),
            expected,
        );
        assert_eq!(recorder.calls().as_slice(), &calls);
    }
}

#[tokio::test]
async fn hook_3_agent_after_reports_mirrors_and_settles_in_order() {
    let row = session();
    let recorder = Recorder {
        disposition: Some(TurnDisposition::Completed),
        turn_key: Some("turn-1"),
        ..admitted()
    };
    let mut hook = completion(TurnDisposition::Completed);
    hook.lifecycle.provider_turn_key = Some("turn-1".into());
    let mut ports = recorder.ports(Some(&row));
    ports.debug_echo_enabled = true;
    assert_response(
        after_agent(&mut hook, &ports)
            .await
            .expect("completed turn"),
        allow(),
    );
    assert_eq!(recorder.calls().as_slice(), &["attention", "mirror", "end"]);
}

#[tokio::test]
async fn hook_3_agent_after_unbound_ignores_payload_owner() {
    let recorder = Recorder::default();
    assert_response(
        after_agent(
            &mut completion(TurnDisposition::Completed),
            &recorder.ports(None),
        )
        .await
        .expect("unbound completion"),
        allow(),
    );
    assert!(recorder.calls().is_empty());
}

#[tokio::test]
async fn hook_3_agent_after_unknown_and_noncompletion_dispositions_skip_mirror() {
    let row = session();
    for (disposition, expected) in [
        (TurnDisposition::Unknown, &["attention"][..]),
        (TurnDisposition::EndedNonUser, &["attention", "end"][..]),
        (TurnDisposition::UserInterrupted, &["attention", "end"][..]),
    ] {
        let recorder = Recorder {
            disposition: Some(disposition),
            ..admitted()
        };
        assert_response(
            after_agent(&mut completion(disposition), &recorder.ports(Some(&row)))
                .await
                .expect("other disposition"),
            allow(),
        );
        assert_eq!(recorder.calls().as_slice(), expected);
    }
}

#[tokio::test]
async fn hook_3_agent_after_shutdown_and_native_child_guards_are_independent() {
    let row = session();
    for (shutdown, child, expected) in [
        (true, false, &["attention", "mirror"][..]),
        (false, true, &["attention", "end"][..]),
        (true, true, &["attention"][..]),
    ] {
        let recorder = Recorder {
            disposition: Some(TurnDisposition::Completed),
            ..admitted()
        };
        let mut hook = completion(TurnDisposition::Completed);
        hook.metadata
            .insert("_native_subagent_binding".into(), json!(child));
        let mut ports = recorder.ports(Some(&row));
        ports.shutting_down = shutdown;
        assert_response(
            after_agent(&mut hook, &ports)
                .await
                .expect("guarded completion"),
            allow(),
        );
        assert_eq!(recorder.calls().as_slice(), expected);
    }
}

#[tokio::test]
async fn hook_3_agent_after_effect_failures_still_allow() {
    let row = session();
    let calls = ["attention", "mirror", "end"];
    for failure in calls {
        let recorder = Recorder {
            disposition: Some(TurnDisposition::Completed),
            failure: Some(failure),
            ..admitted()
        };
        assert_response(
            after_agent(
                &mut completion(TurnDisposition::Completed),
                &recorder.ports(Some(&row)),
            )
            .await
            .expect("best effort completion"),
            allow(),
        );
        assert_eq!(recorder.calls().as_slice(), &calls);
    }
}

#[tokio::test]
async fn hook_3_agent_subagent_start_unbound_ignores_payload_owner() {
    let recorder = Recorder::default();
    assert_response(
        subagent_start(
            &mut supplied_event(HookEventType::SubagentStart),
            &recorder.ports(None),
        )
        .await
        .expect("unbound start"),
        allow(),
    );
    assert!(recorder.calls().is_empty());
}

#[tokio::test]
async fn hook_3_agent_subagent_stop_unbound_ignores_payload_owner() {
    let recorder = Recorder::default();
    assert_response(
        subagent_stop(
            &mut supplied_event(HookEventType::SubagentStop),
            &recorder.ports(None),
        )
        .await
        .expect("unbound stop"),
        allow(),
    );
    assert!(recorder.calls().is_empty());
}

#[tokio::test]
async fn hook_3_agent_subagent_start_targets_verified_owner_once() {
    let row = session();
    let recorder = admitted();
    assert_response(
        subagent_start(
            &mut supplied_event(HookEventType::SubagentStart),
            &recorder.ports(Some(&row)),
        )
        .await
        .expect("admitted start"),
        allow(),
    );
    assert_eq!(recorder.calls().as_slice(), &["increment"]);
}

#[tokio::test]
async fn hook_3_agent_subagent_stop_targets_verified_owner_once() {
    let row = session();
    let recorder = admitted();
    assert_response(
        subagent_stop(
            &mut supplied_event(HookEventType::SubagentStop),
            &recorder.ports(Some(&row)),
        )
        .await
        .expect("admitted stop"),
        allow(),
    );
    assert_eq!(recorder.calls().as_slice(), &["decrement"]);
}

#[tokio::test]
async fn hook_3_agent_subagent_adjustment_failure_still_allows_both_events() {
    let row = session();
    let start = Recorder {
        failure: Some("increment"),
        ..admitted()
    };
    assert_response(
        subagent_start(
            &mut supplied_event(HookEventType::SubagentStart),
            &start.ports(Some(&row)),
        )
        .await
        .expect("failed increment"),
        allow(),
    );
    assert_eq!(start.calls().as_slice(), &["increment"]);
    let stop = Recorder {
        failure: Some("decrement"),
        ..admitted()
    };
    assert_response(
        subagent_stop(
            &mut supplied_event(HookEventType::SubagentStop),
            &stop.ports(Some(&row)),
        )
        .await
        .expect("failed decrement"),
        allow(),
    );
    assert_eq!(stop.calls().as_slice(), &["decrement"]);
}

// Recorded pipeline responses also include ingress metadata. These assertions
// cover only the body after the trace gets past preparation and the webhook.
#[tokio::test]
async fn hook_3_agent_recorded_pipeline_rows_reaching_the_body() {
    let sets = [
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/contracts/pipeline/cases/edge.json"
        )),
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/contracts/pipeline/cases/failures.json"
        )),
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/contracts/pipeline/cases/handlers.json"
        )),
    ];
    let row = session();
    let mut exercised = Vec::new();
    for input in sets {
        let corpus: Value = serde_json::from_str(input).expect("recorded pipeline case file");
        for case in corpus["cases"].as_array().expect("recorded cases") {
            let id = case["id"].as_str().expect("recorded case ID");
            let payload = || case["payload"].as_object().expect("recorded payload");
            match id {
                "claude-first-prompt-activates-deferred-session"
                | "failing-session-task-manager"
                | "failing-session-coordinator"
                | "failing-skill-manager"
                | "failing-call-tool"
                | "failing-workflow-config-resolver"
                | "claude-user-prompt-submit" => {
                    let prompt_text = match payload().get("prompt").and_then(Value::as_str) {
                        Some("Summarise the open tasks in this project.") => {
                            "Summarise the open tasks in this project."
                        }
                        Some("List the failing tests.") => "List the failing tests.",
                        other => panic!("{id}: unexpected prompt {other:?}"),
                    };
                    let failure = (id == "failing-skill-manager").then_some("installed");
                    let recorder = Recorder {
                        prompt: Some(prompt_text),
                        failure,
                        ..admitted()
                    };
                    let mut hook = event(HookEventType::BeforeAgent);
                    hook.data = payload().clone();
                    let mut ports = recorder.ports(Some(&row));
                    ports.skills = Some(&recorder);
                    assert_response(
                        before_agent(&mut hook, &ports)
                            .await
                            .unwrap_or_else(|error| panic!("{id}: {error}")),
                        allow(),
                    );
                    assert_eq!(
                        recorder.calls().as_slice(),
                        &[PARENT, &["intercept", "installed"]].concat()
                    );
                }
                "claude-subagent-start" => {
                    let recorder = admitted();
                    let mut hook = event(HookEventType::SubagentStart);
                    hook.data = payload().clone();
                    assert_response(
                        subagent_start(&mut hook, &recorder.ports(Some(&row)))
                            .await
                            .expect("recorded subagent start"),
                        allow(),
                    );
                    assert_eq!(recorder.calls().as_slice(), &["increment"]);
                }
                "claude-subagent-stop" => {
                    let recorder = admitted();
                    let mut hook = event(HookEventType::SubagentStop);
                    hook.data = payload().clone();
                    assert_response(
                        subagent_stop(&mut hook, &recorder.ports(Some(&row)))
                            .await
                            .expect("recorded subagent stop"),
                        allow(),
                    );
                    assert_eq!(recorder.calls().as_slice(), &["decrement"]);
                }
                "agy-post-invocation" => {
                    let recorder = admitted();
                    let mut hook = completion(TurnDisposition::Unknown);
                    hook.source = SessionSource::Agy;
                    hook.data = payload().clone();
                    assert_response(
                        after_agent(&mut hook, &recorder.ports(Some(&row)))
                            .await
                            .expect("recorded post-invocation"),
                        allow(),
                    );
                    assert_eq!(recorder.calls().as_slice(), &["attention"]);
                }
                // The message processor resolver failed before the handler.
                _ => continue,
            }
            exercised.push(id.to_owned());
        }
    }
    assert_eq!(
        exercised,
        [
            "claude-first-prompt-activates-deferred-session",
            "failing-session-task-manager",
            "failing-session-coordinator",
            "failing-skill-manager",
            "failing-call-tool",
            "failing-workflow-config-resolver",
            "claude-user-prompt-submit",
            "claude-subagent-start",
            "claude-subagent-stop",
            "agy-post-invocation",
        ]
    );
}
