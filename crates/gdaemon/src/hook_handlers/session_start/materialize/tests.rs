use std::{collections::VecDeque, sync::Mutex};

use gobby_workflows::event::{HookEventType, SessionSource};

use super::*;
use crate::hook_handlers::{session_start::admission::StartRowKind, test_support::event};

const MACHINE: Uuid = Uuid::from_u128(301);
const PROJECT: Uuid = Uuid::from_u128(302);
const SESSION: Uuid = Uuid::from_u128(303);
const PREDECESSOR: Uuid = Uuid::from_u128(304);
const EXTERNAL: &str = "d4590186-7198-43d7-8d02-dca2b72f0eb6";
const TRANSCRIPT: &str = "/fixture/session.jsonl";

#[derive(Debug, Eq, PartialEq)]
enum Call {
    Derive {
        external: String,
        row: Option<Uuid>,
    },
    Refresh(Uuid),
    Register {
        prior: Option<Uuid>,
        predecessor: Option<Uuid>,
    },
    Resume(Uuid),
    Compact {
        row: Uuid,
        rotated: Option<String>,
    },
    Read(Uuid),
    Bind {
        retry: bool,
    },
    Effect(LifecycleEffect),
}

struct Script {
    calls: Mutex<VecDeque<Call>>,
    observed: Mutex<Vec<Call>>,
    row: Mutex<Option<LifecycleRow>>,
    transcript: Option<String>,
    transcript_fault: bool,
    write: Result<Option<Uuid>, HandlerError>,
    refused_bind: bool,
    failed_effect: Option<LifecycleEffect>,
}

impl Script {
    fn new(calls: Vec<Call>, row: LifecycleRow) -> Self {
        Self {
            calls: Mutex::new(calls.into()),
            observed: Mutex::default(),
            row: Mutex::new(Some(row)),
            transcript: Some(TRANSCRIPT.into()),
            transcript_fault: false,
            write: Ok(Some(SESSION)),
            refused_bind: false,
            failed_effect: None,
        }
    }

    fn observe(&self, call: Call) {
        assert_eq!(self.calls.lock().unwrap().pop_front().as_ref(), Some(&call));
        self.observed.lock().unwrap().push(call);
    }

    fn assert_exhausted(&self) {
        let remaining = self.calls.lock().unwrap();
        assert!(
            remaining.is_empty(),
            "unobserved lifecycle calls: {remaining:?}"
        );
    }

    fn observed_lifecycle_methods(&self) -> Vec<&'static str> {
        self.observed
            .lock()
            .unwrap()
            .iter()
            .flat_map(|call| -> &'static [&'static str] {
                match call {
                    Call::Resume(_) => {
                        &["rebind_resumed_terminal_session", "cache_session_mapping"]
                    }
                    Call::Register { .. } => &["register_session"],
                    Call::Compact { .. } => &["_notify_session_change", "cache_session_mapping"],
                    Call::Read(_) => &["get"],
                    Call::Effect(LifecycleEffect::RetireClearPredecessor) => {
                        &["bind_native_clear_successor"]
                    }
                    _ => &[],
                }
            })
            .copied()
            .collect()
    }
}

impl StartLifecyclePorts for Script {
    fn derive_transcript<'a>(
        &'a self,
        _: &'a HookEvent,
        row: Option<&'a StartRow>,
        external_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, HandlerError>> {
        Box::pin(async move {
            self.observe(derive(external_id, row.map(|row| row.id)));
            if self.transcript_fault {
                Err(HandlerError::SeamUnavailable {
                    message: "fixture transcript derivation failure".into(),
                })
            } else {
                Ok(self.transcript.clone())
            }
        })
    }

    fn write<'a>(
        &'a self,
        _: &'a HookEvent,
        _: &'a LifecycleScope,
        write: SessionStartWrite<'a>,
        transcript: Option<&'a str>,
    ) -> BoxFut<'a, Result<StartWrite, HandlerError>> {
        Box::pin(async move {
            let call = match write {
                SessionStartWrite::Refresh(row) => Call::Refresh(row.id),
                SessionStartWrite::Register { prior, predecessor } => Call::Register {
                    prior: prior.map(|row| row.id),
                    predecessor: predecessor.map(|row| row.id),
                },
                SessionStartWrite::Resume(row) => Call::Resume(row.id),
                SessionStartWrite::Compact {
                    row,
                    rotated_external_id,
                } => Call::Compact {
                    row: row.id,
                    rotated: rotated_external_id.map(str::to_owned),
                },
            };
            self.observe(call);
            assert_eq!(transcript, self.transcript.as_deref());
            self.write
                .clone()
                .map(|id| id.map_or(StartWrite::Unavailable, StartWrite::Row))
        })
    }

    fn read<'a>(&'a self, id: Uuid) -> BoxFut<'a, Result<Option<LifecycleRow>, HandlerError>> {
        Box::pin(async move {
            self.observe(Call::Read(id));
            Ok(self.row.lock().unwrap().take())
        })
    }

    fn bind_terminal<'a>(
        &'a self,
        _: &'a HookEvent,
        _: &'a LifecycleRow,
        retry: bool,
    ) -> BoxFut<'a, Result<TerminalBinding, HandlerError>> {
        Box::pin(async move {
            self.observe(Call::Bind { retry });
            Ok(if self.refused_bind && !retry {
                TerminalBinding::RetryAfterExpiry
            } else {
                TerminalBinding::Settled
            })
        })
    }

    fn effect<'a>(
        &'a self,
        _: &'a HookEvent,
        row: &'a LifecycleRow,
        effect: LifecycleEffect,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            assert_eq!(row.identity.id, SESSION);
            self.observe(Call::Effect(effect));
            if self.failed_effect == Some(effect) {
                Err(HandlerError::SeamUnavailable {
                    message: "fixture lifecycle effect failure".into(),
                })
            } else {
                Ok(())
            }
        })
    }
}

fn identity(id: Uuid, external: &str, source: SessionSource, status: &str) -> StartRow {
    StartRow {
        id,
        external_id: external.into(),
        machine_id: MACHINE,
        project_id: PROJECT,
        source,
        kind: StartRowKind::Terminal,
        status: Some(status.into()),
    }
}

fn materialized(external: &str, source: SessionSource) -> LifecycleRow {
    LifecycleRow {
        identity: identity(SESSION, external, source, "active"),
        parent_id: None,
        agent_run_id: None,
        transcript_path: Some(TRANSCRIPT.into()),
        terminal_context: None,
        admission: RowAdmission::Live,
    }
}

fn verified_resume() -> VerifiedResume {
    VerifiedResume {
        session_id: SESSION,
        owner: ResumeOwner {
            parent_pid: 4300,
            parent_create_time: Some(1_700_000_000.5),
        },
    }
}

fn scope() -> LifecycleScope {
    LifecycleScope {
        machine: MACHINE,
        project: PROJECT,
        verified_precreated: None,
        verified_resume: None,
        verified_compact: None,
    }
}

fn start(source: SessionSource, external: &str, mode: &str) -> HookEvent {
    let mut event = event(HookEventType::SessionStart);
    event.machine_id = Some(MACHINE.to_string());
    event.project_id = Some(PROJECT.to_string());
    event.session_id = external.into();
    event.source = source;
    event
        .data
        .insert("source".into(), Value::String(mode.into()));
    event
}

fn derive(external: &str, row: Option<Uuid>) -> Call {
    Call::Derive {
        external: external.into(),
        row,
    }
}

fn select(
    mode: StartMode,
    row: Option<StartRow>,
    clear_owner: Option<StartRow>,
) -> StartDisposition {
    StartDisposition::Materialize {
        mode,
        row,
        clear_owner,
    }
}

fn ready(
    external: &str,
    source: SessionSource,
    mode: StartMode,
    pre_created: bool,
) -> MaterializedStart {
    MaterializedStart::Ready {
        row: Box::new(materialized(external, source)),
        mode,
        pre_created,
    }
}

fn common_effects(fresh: bool, clear: bool, retry_terminal: bool) -> Vec<Call> {
    use LifecycleEffect::*;
    let mut calls = Vec::new();
    if fresh {
        calls.push(Call::Effect(ResetFreshIdentity));
    }
    calls.extend([
        Call::Bind { retry: false },
        Call::Effect(PrepareIndex),
        Call::Effect(SeedParentTurn),
    ]);
    if fresh {
        calls.push(Call::Effect(RetireClearPredecessor));
    }
    calls.extend([
        Call::Effect(BindWorkspace),
        Call::Effect(RestoreFoundWorkGate),
        Call::Effect(ExpireStaleTerminal),
    ]);
    if retry_terminal {
        calls.push(Call::Bind { retry: true });
    }
    if clear {
        calls.push(Call::Effect(RecordClearSubmit));
    }
    calls.push(Call::Effect(RegisterTranscript));
    calls
}

fn recorded(name: &str, source: SessionSource) -> (HookEvent, Vec<Value>) {
    let fixtures: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/pipeline/cases/session_start.json",
    )))
    .unwrap();
    let case = fixtures["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["id"] == name)
        .unwrap();
    let payload = case["payload"].as_object().unwrap();
    let mut event = start(
        source,
        payload["session_id"].as_str().unwrap(),
        payload["source"].as_str().unwrap(),
    );
    event.data = payload.clone();
    (
        event,
        case["expect"]["collaborator_calls"]
            .as_array()
            .unwrap()
            .clone(),
    )
}

fn recorded_methods<'a>(calls: &'a [Value], indices: &[usize]) -> Vec<&'a str> {
    indices
        .iter()
        .map(|&index| {
            let operation = &calls[index];
            assert_eq!(operation["collaborator"], "session_manager");
            assert_eq!(operation["outcome"], "ok");
            operation["method"].as_str().unwrap()
        })
        .collect()
}

#[tokio::test]
async fn non_materializing_dispositions_have_no_lifecycle_effects() {
    let script = Script::new(Vec::new(), materialized(EXTERNAL, SessionSource::Claude));
    for (disposition, expected) in [
        (StartDisposition::Skip, MaterializedStart::Skip),
        (StartDisposition::Defer, MaterializedStart::Defer),
        (
            StartDisposition::Refuse("ownership refused".into()),
            MaterializedStart::Refuse("ownership refused".into()),
        ),
    ] {
        let mut event = start(SessionSource::Claude, EXTERNAL, "startup");
        assert_eq!(
            materialize_session_start(&mut event, &scope(), disposition, &script).await,
            Ok(expected)
        );
    }
    script.assert_exhausted();
}

#[tokio::test]
async fn recorded_resume_refreshes_verified_row_before_activation() {
    let source = SessionSource::Claude;
    let (mut event, recorded) = recorded("claude-session-start-resumed", source);
    let external = event.session_id.clone();
    let mut scope = scope();
    scope.verified_resume = Some(verified_resume());
    let row = identity(SESSION, &external, source, "expired");
    let mut calls = vec![
        derive(&external, Some(SESSION)),
        Call::Resume(SESSION),
        Call::Read(SESSION),
    ];
    calls.extend(common_effects(false, false, false));
    let script = Script::new(calls, materialized(&external, source));
    let result = materialize_session_start(
        &mut event,
        &scope,
        select(StartMode::Resume, Some(row), None),
        &script,
    )
    .await;
    assert_eq!(
        result,
        Ok(ready(&external, source, StartMode::Resume, false))
    );
    script.assert_exhausted();
    assert_eq!(
        script.observed_lifecycle_methods(),
        recorded_methods(&recorded, &[5, 6, 7])
    );
}

#[tokio::test]
async fn recorded_clear_retires_predecessor_before_retry_and_composer_submit() {
    let source = SessionSource::Claude;
    let (mut event, recorded) = recorded("claude-session-start-cleared", source);
    let external = event.session_id.clone();
    let predecessor = identity(PREDECESSOR, EXTERNAL, source, "active");
    let mut calls = vec![
        derive(&external, None),
        Call::Register {
            prior: None,
            predecessor: Some(PREDECESSOR),
        },
        Call::Read(SESSION),
    ];
    calls.extend(common_effects(true, true, true));
    let mut script = Script::new(calls, materialized(&external, source));
    script.refused_bind = true;
    let result = materialize_session_start(
        &mut event,
        &scope(),
        select(StartMode::Clear, None, Some(predecessor)),
        &script,
    )
    .await;
    assert_eq!(
        result,
        Ok(ready(&external, source, StartMode::Clear, false))
    );
    script.assert_exhausted();
    assert_eq!(
        script.observed_lifecycle_methods(),
        recorded_methods(&recorded, &[1, 2, 6])
    );
}

#[tokio::test]
async fn recorded_compact_keeps_verified_canonical_provider_identity() {
    let source = SessionSource::Codex;
    let (mut event, recorded) = recorded("codex-session-start-compacted", source);
    let external = event.session_id.clone();
    let mut scope = scope();
    scope.verified_compact = Some(CompactWitness {
        session_id: SESSION,
        previous_external_id: external.clone(),
        rotated_external_id: None,
    });
    let row = identity(SESSION, &external, source, "awaiting_handoff");
    let mut calls = vec![
        derive(&external, Some(SESSION)),
        Call::Compact {
            row: SESSION,
            rotated: None,
        },
        Call::Read(SESSION),
    ];
    calls.extend(common_effects(false, false, false));
    let script = Script::new(calls, materialized(&external, source));
    let result = materialize_session_start(
        &mut event,
        &scope,
        select(StartMode::Compact, Some(row), None),
        &script,
    )
    .await;
    assert_eq!(
        result,
        Ok(ready(&external, source, StartMode::Compact, false))
    );
    script.assert_exhausted();
    assert_eq!(
        script.observed_lifecycle_methods(),
        recorded_methods(&recorded, &[7, 9, 10])
    );
    assert_eq!(event.session_id, external);
}

#[tokio::test]
async fn raw_session_start_fields_cannot_authorize_resume_or_compact() {
    let source = SessionSource::Claude;
    let script = Script::new(Vec::new(), materialized(EXTERNAL, source));
    for mode in [StartMode::Resume, StartMode::Compact] {
        let mut event = start(source, EXTERNAL, mode.as_str());
        event
            .data
            .insert("previous_session_id".into(), Value::String(EXTERNAL.into()));
        let row = identity(SESSION, EXTERNAL, source, "expired");
        let result =
            materialize_session_start(&mut event, &scope(), select(mode, Some(row), None), &script)
                .await;
        assert!(matches!(result, Ok(MaterializedStart::Refuse(_))));
    }
    script.assert_exhausted();
}

#[tokio::test]
async fn precreated_start_refreshes_existing_row_without_registration() {
    let source = SessionSource::Claude;
    let row = identity(SESSION, EXTERNAL, source, "active");
    let mut event = start(source, EXTERNAL, "startup");
    let mut calls = vec![
        derive(EXTERNAL, Some(SESSION)),
        Call::Refresh(SESSION),
        Call::Read(SESSION),
    ];
    use LifecycleEffect::*;
    calls.extend([
        Call::Bind { retry: false },
        Call::Effect(ExpireStaleTerminal),
        Call::Bind { retry: true },
        Call::Effect(RegisterTranscript),
        Call::Effect(PrepareIndex),
        Call::Effect(BindWorkspace),
        Call::Effect(RestoreFoundWorkGate),
        Call::Effect(SeedParentTurn),
    ]);
    let mut script = Script::new(calls, materialized(EXTERNAL, source));
    script.refused_bind = true;
    let result = materialize_session_start(
        &mut event,
        &scope(),
        StartDisposition::PreCreated(row),
        &script,
    )
    .await;
    assert_eq!(
        result,
        Ok(ready(EXTERNAL, source, StartMode::Startup, true))
    );
    script.assert_exhausted();
}

#[tokio::test]
async fn fresh_start_and_expired_startup_use_registration_with_distinct_context() {
    let source = SessionSource::Claude;
    for (mode, prior, fresh) in [
        (StartMode::New, None, true),
        (
            StartMode::Startup,
            Some(identity(SESSION, EXTERNAL, source, "expired")),
            false,
        ),
    ] {
        let mut event = start(source, EXTERNAL, mode.as_str());
        let mut calls = vec![
            derive(EXTERNAL, None),
            Call::Register {
                prior: prior.as_ref().map(|row| row.id),
                predecessor: None,
            },
            Call::Read(SESSION),
        ];
        calls.extend(common_effects(fresh, false, false));
        let script = Script::new(calls, materialized(EXTERNAL, source));
        let result = materialize_session_start(
            &mut event,
            &scope(),
            select(mode.clone(), prior, None),
            &script,
        )
        .await;
        assert_eq!(result, Ok(ready(EXTERNAL, source, mode, false)));
        script.assert_exhausted();
    }
}

#[tokio::test]
async fn resume_without_registered_row_starts_with_fresh_identity() {
    let source = SessionSource::Claude;
    let mut event = start(source, EXTERNAL, "resume");
    event.data.insert("agent_depth".into(), Value::from(3));
    event.task_id = Some("inherited-task".into());
    let mut calls = vec![
        derive(EXTERNAL, None),
        Call::Register {
            prior: None,
            predecessor: None,
        },
        Call::Read(SESSION),
    ];
    calls.extend(common_effects(true, false, false));
    let script = Script::new(calls, materialized(EXTERNAL, source));

    let result = materialize_session_start(
        &mut event,
        &scope(),
        select(StartMode::Resume, None, None),
        &script,
    )
    .await;

    assert_eq!(
        result,
        Ok(ready(EXTERNAL, source, StartMode::Resume, false))
    );
    assert_eq!(event.data.get("agent_depth"), None);
    assert_eq!(event.task_id, None);
    script.assert_exhausted();
}

#[tokio::test]
async fn verified_droid_rotation_uses_previous_id_and_fresh_transcript_derivation() {
    let source = SessionSource::Droid;
    let observed = "11c3da58-f686-413e-85ff-3e866783b344";
    let mut event = start(source, observed, "compact");
    event
        .data
        .insert("previous_session_id".into(), Value::String(EXTERNAL.into()));
    let row = identity(SESSION, EXTERNAL, source, "awaiting_handoff");
    let mut scope = scope();
    scope.verified_compact = Some(CompactWitness {
        session_id: SESSION,
        previous_external_id: EXTERNAL.into(),
        rotated_external_id: Some(observed.into()),
    });
    let mut calls = vec![
        derive(observed, None),
        Call::Compact {
            row: SESSION,
            rotated: Some(observed.into()),
        },
        Call::Read(SESSION),
    ];
    calls.extend(common_effects(false, false, false));
    let script = Script::new(calls, materialized(observed, source));
    let result = materialize_session_start(
        &mut event,
        &scope,
        select(StartMode::Compact, Some(row), None),
        &script,
    )
    .await;
    assert_eq!(
        result,
        Ok(ready(observed, source, StartMode::Compact, false))
    );
    assert_eq!(event.session_id, observed);
    script.assert_exhausted();
}

#[tokio::test]
async fn canonical_compact_rebinds_event_identity_without_rotating_row() {
    let source = SessionSource::Codex;
    let observed = "11c3da58-f686-413e-85ff-3e866783b345";
    let mut event = start(source, observed, "compact");
    let row = identity(SESSION, EXTERNAL, source, "awaiting_handoff");
    let mut scope = scope();
    scope.verified_compact = Some(CompactWitness {
        session_id: SESSION,
        previous_external_id: EXTERNAL.into(),
        rotated_external_id: None,
    });
    let mut calls = vec![
        derive(EXTERNAL, Some(SESSION)),
        Call::Compact {
            row: SESSION,
            rotated: None,
        },
        Call::Read(SESSION),
    ];
    calls.extend(common_effects(false, false, false));
    let script = Script::new(calls, materialized(EXTERNAL, source));
    let result = materialize_session_start(
        &mut event,
        &scope,
        select(StartMode::Compact, Some(row), None),
        &script,
    )
    .await;
    assert_eq!(
        result,
        Ok(ready(EXTERNAL, source, StartMode::Compact, false))
    );
    assert_eq!(event.session_id, EXTERNAL);
    assert_eq!(
        event.metadata.get("_observed_external_id"),
        Some(&Value::String(observed.into()))
    );
    script.assert_exhausted();
}

#[tokio::test]
async fn failed_or_empty_registration_has_no_activation() {
    let source = SessionSource::Claude;
    let fault = HandlerError::SeamUnavailable {
        message: "fixture registration failure".into(),
    };
    for (write, expected) in [
        (Err(fault.clone()), Err(fault)),
        (Ok(None), Ok(MaterializedStart::WithoutRow)),
    ] {
        let mut script = Script::new(
            vec![
                derive(EXTERNAL, None),
                Call::Register {
                    prior: None,
                    predecessor: None,
                },
            ],
            materialized(EXTERNAL, source),
        );
        script.write = write;
        let mut event = start(source, EXTERNAL, "new");
        let result = materialize_session_start(
            &mut event,
            &scope(),
            select(StartMode::New, None, None),
            &script,
        )
        .await;
        assert_eq!(result, expected);
        script.assert_exhausted();
    }
}

#[tokio::test]
async fn foreign_selected_row_cannot_reach_transcript_or_write() {
    let source = SessionSource::Claude;
    let mut row = identity(SESSION, EXTERNAL, source, "active");
    row.machine_id = Uuid::from_u128(399);
    let script = Script::new(Vec::new(), materialized(EXTERNAL, source));
    let mut event = start(source, EXTERNAL, "startup");
    let result = materialize_session_start(
        &mut event,
        &scope(),
        StartDisposition::PreCreated(row),
        &script,
    )
    .await;
    assert!(matches!(result, Ok(MaterializedStart::Refuse(_))));
    script.assert_exhausted();
}

#[tokio::test]
async fn precreated_placeholder_in_another_project_requires_verified_owner() {
    let source = SessionSource::Claude;
    let mut row = materialized(EXTERNAL, source);
    let owner_project = Uuid::from_u128(398);
    row.identity.project_id = owner_project;
    let mut selected = row.identity.clone();
    selected.external_id = SESSION.to_string();
    let mut event = start(source, EXTERNAL, "startup");
    let script = Script::new(Vec::new(), materialized(EXTERNAL, source));
    let result = materialize_session_start(
        &mut event,
        &scope(),
        StartDisposition::PreCreated(selected.clone()),
        &script,
    )
    .await;
    assert!(matches!(result, Ok(MaterializedStart::Refuse(_))));
    script.assert_exhausted();

    use LifecycleEffect::*;
    let script = Script::new(
        vec![
            derive(EXTERNAL, Some(SESSION)),
            Call::Refresh(SESSION),
            Call::Read(SESSION),
            Call::Bind { retry: false },
            Call::Effect(ExpireStaleTerminal),
            Call::Effect(RegisterTranscript),
            Call::Effect(PrepareIndex),
            Call::Effect(BindWorkspace),
            Call::Effect(RestoreFoundWorkGate),
            Call::Effect(SeedParentTurn),
        ],
        row,
    );
    let mut scope = scope();
    scope.verified_precreated = Some(SESSION);
    let result = materialize_session_start(
        &mut event,
        &scope,
        StartDisposition::PreCreated(selected),
        &script,
    )
    .await;
    assert!(
        matches!(result, Ok(MaterializedStart::Ready { row, pre_created: true, .. }) if row.identity.project_id == owner_project)
    );
    assert_eq!(event.project_id, Some(owner_project.to_string()));
    script.assert_exhausted();
}

#[tokio::test]
async fn row_changed_after_registration_cannot_authorize_activation() {
    let source = SessionSource::Claude;
    let mut row = materialized(EXTERNAL, source);
    row.identity.source = SessionSource::Codex;
    let script = Script::new(
        vec![
            derive(EXTERNAL, None),
            Call::Register {
                prior: None,
                predecessor: None,
            },
            Call::Read(SESSION),
        ],
        row,
    );
    let mut event = start(source, EXTERNAL, "new");
    let result = materialize_session_start(
        &mut event,
        &scope(),
        select(StartMode::New, None, None),
        &script,
    )
    .await;
    assert!(matches!(result, Ok(MaterializedStart::Refuse(_))));
    script.assert_exhausted();
}

/// C1 (RED 5376, PASS guard). A startup may keep an expired row only when that row was already
/// expired when the start selected it. A row selected active that reads back expired changed
/// under the start, so it is refused before any effect.
#[tokio::test]
async fn startup_over_an_active_row_that_reads_back_expired_is_refused() {
    let source = SessionSource::Claude;
    let mut row = materialized(EXTERNAL, source);
    row.identity.status = Some("expired".into());
    let prior = identity(SESSION, EXTERNAL, source, "active");
    let script = Script::new(
        vec![
            derive(EXTERNAL, None),
            Call::Register {
                prior: Some(prior.id),
                predecessor: None,
            },
            Call::Read(SESSION),
        ],
        row,
    );
    let mut event = start(source, EXTERNAL, "startup");
    let result = materialize_session_start(
        &mut event,
        &scope(),
        select(StartMode::Startup, Some(prior), None),
        &script,
    )
    .await;
    assert!(
        matches!(result, Ok(MaterializedStart::Refuse(_))),
        "{result:?}"
    );
    script.assert_exhausted();
}

#[tokio::test]
async fn ineligible_resume_refuses_before_read_or_activation() {
    let source = SessionSource::Claude;
    let row = identity(SESSION, EXTERNAL, source, "expired");
    let mut scope = scope();
    scope.verified_resume = Some(verified_resume());
    let mut event = start(source, EXTERNAL, "resume");
    let mut script = Script::new(
        vec![derive(EXTERNAL, Some(SESSION)), Call::Resume(SESSION)],
        materialized(EXTERNAL, source),
    );
    script.write = Ok(None);
    let result = materialize_session_start(
        &mut event,
        &scope,
        select(StartMode::Resume, Some(row), None),
        &script,
    )
    .await;
    // S21: Python's rebind returning nothing raises this text, and the start blocks with it
    // (src/gobby/hooks/event_handlers/_session_start/handoff.py:248, flow.py:374-376).
    let expected = format!("Session {SESSION} is ineligible for explicit resume");
    assert!(
        matches!(&result, Ok(MaterializedStart::Refuse(reason)) if *reason == expected),
        "{result:?}"
    );
    script.assert_exhausted();
}

#[tokio::test]
async fn clear_predecessor_effect_failure_preserves_remaining_lifecycle_order() {
    let source = SessionSource::Claude;
    let mut event = start(source, EXTERNAL, "clear");
    let predecessor = identity(PREDECESSOR, "previous", source, "active");
    let mut calls = vec![
        derive(EXTERNAL, None),
        Call::Register {
            prior: None,
            predecessor: Some(PREDECESSOR),
        },
        Call::Read(SESSION),
    ];
    calls.extend(common_effects(true, true, true));
    let mut script = Script::new(calls, materialized(EXTERNAL, source));
    script.refused_bind = true;
    script.failed_effect = Some(LifecycleEffect::RetireClearPredecessor);
    let result = materialize_session_start(
        &mut event,
        &scope(),
        select(StartMode::Clear, None, Some(predecessor)),
        &script,
    )
    .await;
    assert_eq!(result, Ok(ready(EXTERNAL, source, StartMode::Clear, false)));
    script.assert_exhausted();
}

#[tokio::test]
async fn transcript_unavailable_skips_transcript_tracking() {
    let source = SessionSource::Claude;
    let mut event = start(source, EXTERNAL, "new");
    let mut calls = vec![
        derive(EXTERNAL, None),
        Call::Register {
            prior: None,
            predecessor: None,
        },
        Call::Read(SESSION),
    ];
    calls.extend(
        common_effects(true, false, false)
            .into_iter()
            .filter(|call| call != &Call::Effect(LifecycleEffect::RegisterTranscript)),
    );
    let mut row = materialized(EXTERNAL, source);
    row.transcript_path = None;
    let mut script = Script::new(calls, row);
    script.transcript = None;
    let result = materialize_session_start(
        &mut event,
        &scope(),
        select(StartMode::New, None, None),
        &script,
    )
    .await;
    assert!(
        matches!(result, Ok(MaterializedStart::Ready { row, mode: StartMode::New, pre_created: false }) if row.transcript_path.is_none())
    );
    script.assert_exhausted();
}

#[tokio::test]
async fn transcript_derivation_error_prevents_row_write() {
    let source = SessionSource::Claude;
    let mut event = start(source, EXTERNAL, "new");
    let mut script = Script::new(vec![derive(EXTERNAL, None)], materialized(EXTERNAL, source));
    script.transcript_fault = true;
    let result = materialize_session_start(
        &mut event,
        &scope(),
        select(StartMode::New, None, None),
        &script,
    )
    .await;
    assert_eq!(
        result,
        Err(HandlerError::SeamUnavailable {
            message: "fixture transcript derivation failure".into()
        })
    );
    script.assert_exhausted();
}

#[tokio::test]
async fn absent_compact_write_target_blocks_before_activation() {
    let source = SessionSource::Codex;
    let mut event = start(source, EXTERNAL, "compact");
    let mut scope = scope();
    scope.verified_compact = Some(CompactWitness {
        session_id: SESSION,
        previous_external_id: EXTERNAL.into(),
        rotated_external_id: None,
    });
    let row = identity(SESSION, EXTERNAL, source, "awaiting_handoff");
    let mut script = Script::new(
        vec![
            derive(EXTERNAL, Some(SESSION)),
            Call::Compact {
                row: SESSION,
                rotated: None,
            },
        ],
        materialized(EXTERNAL, source),
    );
    script.write = Ok(None);
    let result = materialize_session_start(
        &mut event,
        &scope,
        select(StartMode::Compact, Some(row), None),
        &script,
    )
    .await;
    // S22: Python blocks a compact start whose reactivation returned no session id
    // (src/gobby/hooks/event_handlers/_session_start/flow.py:412-416), with this text.
    assert!(
        matches!(
            &result,
            Ok(MaterializedStart::Refuse(reason))
                if reason == "Compact reactivation did not return a session ID."
        ),
        "{result:?}"
    );
    script.assert_exhausted();
}

/// Parity (operator Q1, lead 5909dc81): when the compact identity lookup fails, Python keeps
/// source compact with no session (handoff.py:89-90, :113-119) and registers a new session
/// (flow.py:382-401). Native must allow and register; it must not refuse as unverified.
#[tokio::test]
async fn compact_without_a_selected_row_registers_a_new_session() {
    let source = SessionSource::Claude;
    let mut event = start(source, EXTERNAL, "compact");
    let mut calls = vec![
        derive(EXTERNAL, None),
        Call::Register {
            prior: None,
            predecessor: None,
        },
        Call::Read(SESSION),
    ];
    calls.extend(common_effects(false, false, false));
    let script = Script::new(calls, materialized(EXTERNAL, source));

    let result = materialize_session_start(
        &mut event,
        &scope(),
        select(StartMode::Compact, None, None),
        &script,
    )
    .await;

    assert_eq!(
        result,
        Ok(ready(EXTERNAL, source, StartMode::Compact, false))
    );
    script.assert_exhausted();
}

#[tokio::test]
async fn precreated_row_disappearing_after_refresh_cannot_activate() {
    let source = SessionSource::Claude;
    let row = identity(SESSION, EXTERNAL, source, "active");
    let script = Script::new(
        vec![
            derive(EXTERNAL, Some(SESSION)),
            Call::Refresh(SESSION),
            Call::Read(SESSION),
        ],
        materialized(EXTERNAL, source),
    );
    *script.row.lock().unwrap() = None;
    let mut event = start(source, EXTERNAL, "startup");
    let result = materialize_session_start(
        &mut event,
        &scope(),
        StartDisposition::PreCreated(row),
        &script,
    )
    .await;
    assert!(matches!(result, Ok(MaterializedStart::Refuse(_))));
    script.assert_exhausted();
}
