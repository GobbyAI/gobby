use std::{collections::VecDeque, sync::Mutex};

use gobby_workflows::event::HookEventType;
use serde_json::json;

use super::*;
use crate::hook_handlers::test_support::event;

const HUB: Uuid = Uuid::from_u128(201);
const FOREIGN: Uuid = Uuid::from_u128(202);
const PROJECT: Uuid = Uuid::from_u128(203);
const OTHER_PROJECT: Uuid = Uuid::from_u128(204);
const EXTERNAL: Uuid = Uuid::from_u128(205);
const LAUNCH: Uuid = Uuid::from_u128(206);

#[derive(Debug, PartialEq)]
enum Call {
    SearchClearSeat,
    Enrich(Option<ClearSeat>),
    Get(Uuid),
    Exact(Uuid, String, StartRowKind),
    Across(String),
    Bind(Uuid),
    Project,
    Compact(Option<Uuid>),
    StopClear(Uuid),
    Mark(StartMode),
}

struct Script {
    scope: EpochScope,
    resolved_project: Option<Uuid>,
    steps: Mutex<VecDeque<(Call, Result<Value, HandlerError>)>>,
    observed: Mutex<Vec<Call>>,
}

impl Script {
    fn local(steps: impl IntoIterator<Item = (Call, Result<Value, HandlerError>)>) -> Self {
        Self {
            scope: EpochScope::Local,
            resolved_project: None,
            steps: Mutex::new(steps.into_iter().collect()),
            observed: Mutex::default(),
        }
    }

    fn answer(&self, call: Call) -> Result<Value, HandlerError> {
        let (expected, value) = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| panic!("unexpected SessionStart call: {call:?}"));
        assert_eq!(call, expected);
        self.observed.lock().unwrap().push(call);
        value
    }
}

macro_rules! assert_admission {
    ($ports:expr, $event:expr, $expected:expr $(,)?) => {{
        let ports = &$ports;
        assert_eq!(
            admit_session_start($event, ports).await,
            $expected,
            "SessionStart admission disposition",
        );
        let steps = ports.steps.lock().unwrap();
        assert!(steps.is_empty(), "missing SessionStart calls: {steps:?}");
    }};
}

impl StartAdmissionPorts for Script {
    fn scope(&self) -> EpochScope {
        self.scope
    }

    fn hub_machine(&self) -> Uuid {
        HUB
    }

    fn resolved_project(&self) -> Option<Uuid> {
        self.resolved_project
    }

    fn search_clear_seat<'a>(
        &'a self,
        _: &'a HookEvent,
    ) -> BoxFut<'a, Result<ClearSeat, HandlerError>> {
        Box::pin(async move {
            self.answer(Call::SearchClearSeat).map(|value| ClearSeat {
                thread_id: value["thread_id"].as_str().map(str::to_owned),
                owner: value["owner"]
                    .as_str()
                    .and_then(|owner| Uuid::parse_str(owner).ok()),
                origin: value["origin"].as_str().map(str::to_owned),
            })
        })
    }

    fn enrich_terminal<'a>(
        &'a self,
        _: &'a HookEvent,
        clear_seat: Option<&'a ClearSeat>,
    ) -> BoxFut<'a, StartTerminal> {
        Box::pin(async move {
            let mut context = self
                .answer(Call::Enrich(clear_seat.cloned()))
                .unwrap()
                .as_object()
                .unwrap()
                .clone();
            let verified_owner = context
                .remove("verified_owner")
                .and_then(|owner| Uuid::parse_str(owner.as_str()?).ok());
            StartTerminal {
                context,
                verified_owner,
            }
        })
    }

    fn lookup<'a>(
        &'a self,
        _: &'a HookEvent,
        query: StartLookup<'a>,
    ) -> BoxFut<'a, Result<Option<StartRow>, HandlerError>> {
        Box::pin(async move {
            let call = match query {
                StartLookup::Id(id) => Call::Get(id),
                StartLookup::Exact {
                    project,
                    external_id,
                    kind,
                } => Call::Exact(project, external_id.to_owned(), kind),
                StartLookup::AcrossProjects { external_id, .. } => {
                    Call::Across(external_id.to_owned())
                }
            };
            self.answer(call).map(to_row)
        })
    }

    fn bind_launch<'a>(
        &'a self,
        _: &'a HookEvent,
        row: &'a StartRow,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move { self.answer(Call::Bind(row.id)).map(drop) })
    }

    fn resolve_project<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<Option<Uuid>, HandlerError>> {
        Box::pin(async move {
            assert!(event.project_id.is_none());
            assert!(!event.data.contains_key("project_id"));
            self.answer(Call::Project).map(|value| {
                let project = value.as_str().map(|id| Uuid::parse_str(id).unwrap());
                event.project_id = project.map(|id| id.to_string());
                project
            })
        })
    }

    fn match_compact<'a>(
        &'a self,
        _: &'a HookEvent,
        row: Option<&'a StartRow>,
    ) -> BoxFut<'a, Result<CompactMatch, HandlerError>> {
        Box::pin(async move {
            self.answer(Call::Compact(row.map(|row| row.id)))
                .map(|value| {
                    if let Some(reason) = value["refuse"].as_str() {
                        CompactMatch::Refuse(reason.to_owned())
                    } else {
                        to_row(value).map_or(CompactMatch::None, CompactMatch::Canonical)
                    }
                })
        })
    }

    fn stop_spawned_clear<'a>(
        &'a self,
        row: &'a StartRow,
    ) -> BoxFut<'a, Result<bool, HandlerError>> {
        Box::pin(async move {
            self.answer(Call::StopClear(row.id))
                .map(|value| value.as_bool().expect("scripted clear decision"))
        })
    }

    fn record_deferral<'a>(
        &'a self,
        _: &'a HookEvent,
        mode: &'a StartMode,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move { self.answer(Call::Mark(mode.clone())).map(drop) })
    }
}

fn to_row(value: Value) -> Option<StartRow> {
    let id = Uuid::parse_str(value["id"].as_str()?).unwrap();
    Some(StartRow {
        id,
        external_id: value["external_id"].as_str().unwrap().to_owned(),
        machine_id: Uuid::parse_str(value["machine_id"].as_str().unwrap()).unwrap(),
        project_id: Uuid::parse_str(value["project_id"].as_str().unwrap()).unwrap(),
        source: if value["source"] == "codex" {
            SessionSource::Codex
        } else {
            SessionSource::Claude
        },
        kind: if value["kind"] == "web_chat" {
            StartRowKind::WebChat
        } else {
            StartRowKind::Terminal
        },
        status: value["status"].as_str().map(str::to_owned),
    })
}

fn row(id: Uuid, external_id: Uuid, status: &str) -> Value {
    json!({
        "id": id, "external_id": external_id, "machine_id": HUB,
        "project_id": PROJECT, "kind": "terminal", "status": status, "source": "claude",
    })
}

fn start(source: SessionSource, mode: &str) -> HookEvent {
    let mut start = event(HookEventType::SessionStart);
    start.source = source;
    start.session_id = EXTERNAL.to_string();
    start.machine_id = Some(HUB.to_string());
    start.data.insert("source".into(), json!(mode));
    start
}

fn miss(call: Call) -> (Call, Result<Value, HandlerError>) {
    (call, Ok(Value::Null))
}

fn succeeds(call: Call, answer: Value) -> (Call, Result<Value, HandlerError>) {
    (call, Ok(answer))
}

fn fault(message: &str) -> HandlerError {
    HandlerError::SeamUnavailable {
        message: message.into(),
    }
}

fn exact(kind: StartRowKind) -> Call {
    Call::Exact(PROJECT, EXTERNAL.to_string(), kind)
}

fn fresh_miss() -> Vec<(Call, Result<Value, HandlerError>)> {
    fresh_miss_for(EXTERNAL)
}

fn fresh_miss_for(external_id: Uuid) -> Vec<(Call, Result<Value, HandlerError>)> {
    vec![
        succeeds(Call::Enrich(None), json!({})),
        miss(Call::Get(external_id)),
        succeeds(Call::Project, json!(PROJECT)),
        miss(Call::Exact(
            PROJECT,
            external_id.to_string(),
            StartRowKind::WebChat,
        )),
        miss(Call::Exact(
            PROJECT,
            external_id.to_string(),
            StartRowKind::Terminal,
        )),
        miss(Call::Across(external_id.to_string())),
    ]
}

macro_rules! corpus {
    ($file:literal) => {
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/contracts/pipeline/cases/",
            $file
        ))
    };
}

fn from_recorded_delivery(delivery: &Value) -> (Uuid, HookEvent) {
    let payload = delivery["payload"]
        .as_object()
        .expect("corpus input object");
    let external_id = ["session_id", "sessionId", "conversationId"]
        .iter()
        .find_map(|key| payload.get(*key).and_then(Value::as_str))
        .expect("recorded provider session ID");
    let source = SessionSource::from_wire(delivery["source"].as_str().unwrap())
        .expect("recorded startup provider");
    let mut event = start(source, payload["source"].as_str().unwrap());
    event.session_id = external_id.to_owned();
    event.data = payload.clone();
    event.data.insert("machine_id".into(), json!(HUB));
    (Uuid::parse_str(external_id).unwrap(), event)
}

#[tokio::test]
async fn recorded_fresh_start_has_the_expected_admission_trace() {
    let cases: Value = serde_json::from_str(corpus!("handlers.json")).unwrap();
    let case = cases["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "claude-session-start")
        .unwrap();
    let (external_id, mut event) = from_recorded_delivery(case);
    let mut steps = fresh_miss_for(external_id);
    let project_lookup = steps.remove(2);
    steps.insert(0, project_lookup);
    steps.push(miss(Call::Mark(StartMode::Startup)));
    let mut ports = Script::local(steps);
    ports.resolved_project = ports.resolve_project(&mut event).await.unwrap();
    assert_admission!(ports, &mut event, Ok(StartDisposition::Defer));
    let observed = ports.observed.lock().unwrap();
    let owner_calls: Vec<_> = observed
        .iter()
        .filter_map(|call| {
            let (owner, method) = match call {
                Call::Enrich(_) => return None,
                Call::Project => ("resolve_project_id", "__call__"),
                Call::Get(_) => ("session_manager", "get"),
                Call::Exact(..) => ("session_manager", "find_by_external_id"),
                Call::Across(_) => ("session_manager", "find_by_external_id_any_project"),
                Call::Mark(_) => ("session_manager", "db"),
                unexpected => panic!("unmapped recorded fresh-start operation: {unexpected:?}"),
            };
            Some(json!({"collaborator":owner, "method":method, "outcome":"ok"}))
        })
        .collect();
    let recorded = case["expect"]["collaborator_calls"].as_array().unwrap();
    let (broadcast, recorded_admission) = recorded.split_last().unwrap();
    assert_eq!(owner_calls.as_slice(), recorded_admission);
    assert_eq!(broadcast["collaborator"], "broadcaster");
}

#[tokio::test]
async fn recorded_project_fault_propagates_at_the_resolver_boundary() {
    let fixtures: Value = serde_json::from_str(corpus!("failures.json")).unwrap();
    let case = fixtures["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "failing-resolve-project-id")
        .unwrap();
    let (id, mut event) = from_recorded_delivery(case);
    let expected = case["expect"]["collaborator_calls"].as_array().unwrap();
    assert_eq!(case["expect"]["raised"], "CollaboratorFailure");
    assert_eq!(
        expected,
        &[json!({
            "collaborator":"resolve_project_id", "method":"__call__", "outcome":"failed",
        })]
    );
    let error = fault("recorded resolver fault");
    assert_admission!(
        Script::local([
            succeeds(Call::Enrich(None), json!({})),
            miss(Call::Get(id)),
            (Call::Project, Err(error.clone())),
        ]),
        &mut event,
        Err(error)
    );
}

#[tokio::test]
async fn each_active_recorded_startup_setup_reaches_deferral() {
    let fixtures = [
        corpus!("edge.json"),
        corpus!("failures.json"),
        corpus!("handlers.json"),
        corpus!("session_start.json"),
    ];
    let mut count = 0;
    for fixture in fixtures {
        let cases: Value = serde_json::from_str(fixture).unwrap();
        for case in cases["cases"].as_array().unwrap() {
            if matches!(
                case["id"].as_str(),
                Some("codex-pre-model-request" | "codex-post-model-request")
            ) {
                continue;
            }
            for delivery in case["setup"].as_array().into_iter().flatten() {
                if !matches!(
                    delivery["hook_type"].as_str(),
                    Some("SessionStart" | "session-start" | "session_start")
                ) {
                    continue;
                }
                let (id, mut event) = from_recorded_delivery(delivery);
                let reported = match event.data["source"].as_str().unwrap() {
                    "startup" => StartMode::Startup,
                    "new" => StartMode::New,
                    mode => panic!("unexpected setup startup mode: {mode}"),
                };
                let mut steps = fresh_miss_for(id);
                steps.push(miss(Call::Mark(reported)));
                assert_admission!(
                    Script::local(steps),
                    &mut event,
                    Ok(StartDisposition::Defer)
                );
                count += 1;
            }
        }
    }
    assert_eq!(count, 63);
}

#[tokio::test]
async fn admission_guards_precede_collaborators() {
    let mut no_machine = start(SessionSource::Claude, "startup");
    no_machine.machine_id = None;
    let mut wrong_machine = start(SessionSource::Claude, "startup");
    wrong_machine.machine_id = Some(FOREIGN.to_string());
    for mut event in [no_machine, wrong_machine] {
        let ports = Script::local([]);
        assert!(matches!(
            admit_session_start(&mut event, &ports).await,
            Err(HandlerError::Ingress { .. })
        ));
        assert!(ports.observed.lock().unwrap().is_empty());
    }

    let mut child = start(SessionSource::Claude, "startup");
    child
        .metadata
        .insert("_native_subagent_binding".into(), json!(true));
    let mut blank = start(SessionSource::Claude, "startup");
    blank.session_id = " ".into();
    for mut event in [child, blank] {
        assert_admission!(Script::local([]), &mut event, Ok(StartDisposition::Skip));
    }

    let mut event = start(SessionSource::Claude, "startup");
    assert_admission!(
        Script::local([succeeds(Call::Enrich(None), json!({"gobby_acp_child":"1"}))]),
        &mut event,
        Ok(StartDisposition::Skip)
    );
}

#[tokio::test]
async fn active_precreated_row_wins_and_inactive_startup_is_ignored() {
    for (status, active) in [("active", true), ("expired", false), ("deleted", false)] {
        let lookup = row(EXTERNAL, EXTERNAL, status);
        let expected = if active {
            StartDisposition::PreCreated(to_row(lookup.clone()).unwrap())
        } else {
            StartDisposition::Skip
        };
        assert_admission!(
            Script::local([
                succeeds(Call::Enrich(None), json!({"verified_owner":EXTERNAL})),
                succeeds(Call::Get(EXTERNAL), lookup),
            ]),
            &mut start(SessionSource::Claude, "startup"),
            Ok(expected)
        );
    }
}

#[tokio::test]
async fn launch_hint_binds_only_the_current_or_unbound_conversation() {
    for external_id in [EXTERNAL, LAUNCH] {
        let lookup = row(LAUNCH, external_id, "active");
        let settled = row(LAUNCH, EXTERNAL, "active");
        assert_admission!(
            Script::local([
                succeeds(Call::Enrich(None), json!({"verified_owner":LAUNCH})),
                miss(Call::Get(EXTERNAL)),
                succeeds(Call::Get(LAUNCH), lookup.clone()),
                miss(Call::Bind(LAUNCH)),
            ]),
            &mut start(SessionSource::Claude, "startup"),
            Ok(StartDisposition::PreCreated(to_row(settled).unwrap())),
        );
    }

    let mut steps = fresh_miss();
    steps[0] = succeeds(Call::Enrich(None), json!({"verified_owner":LAUNCH}));
    let stale = row(LAUNCH, FOREIGN, "active");
    steps.insert(2, succeeds(Call::Get(LAUNCH), stale.clone()));
    steps.push(succeeds(Call::Get(LAUNCH), stale.clone()));
    steps.push(succeeds(Call::StopClear(LAUNCH), json!(false)));
    steps.push(miss(Call::Mark(StartMode::Startup)));
    assert_admission!(
        Script::local(steps),
        &mut start(SessionSource::Claude, "startup"),
        Ok(StartDisposition::Defer),
    );
}

#[tokio::test]
async fn launch_bind_failure_keeps_the_scoped_lookup_path_available() {
    let mut steps = fresh_miss();
    steps[0] = succeeds(Call::Enrich(None), json!({"verified_owner":LAUNCH}));
    let row = row(LAUNCH, LAUNCH, "active");
    steps.splice(
        2..2,
        [
            succeeds(Call::Get(LAUNCH), row.clone()),
            (Call::Bind(LAUNCH), Err(fault("launch identity bind"))),
        ],
    );
    steps.push(succeeds(Call::Get(LAUNCH), row));
    steps.push(miss(Call::Mark(StartMode::Startup)));
    assert_admission!(
        Script::local(steps),
        &mut start(SessionSource::Claude, "startup"),
        Ok(StartDisposition::Defer),
    );
}

#[test]
fn bound_precreated_admission_carries_the_settled_external_id() -> anyhow::Result<()> {
    use std::sync::Arc;

    use gobby_sessions::{
        hook_rows::{
            HookLaunchBinding, HookLaunchRowKind, HookMutationScope, HookRegistration, HookRows,
            RegistrationParent,
        },
        mutate::StatusSink,
        transcripts::paths::TranscriptFolders,
    };

    use crate::hook_handlers::{
        session_start::materialize::{LifecycleScope, SessionStartWrite, native::NativeStartRows},
        test_support::with_hook_database,
    };

    with_hook_database(async |pool| {
        let user = Uuid::from_u128(207);
        let db = pool.get().await?;
        db.execute("INSERT INTO users (id, email, name, password_hash) VALUES ($1, 'launch@example.invalid', 'Fixture', 'unused')", &[&user]).await?;
        db.execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
            &[&HUB, &user],
        )
        .await?;
        db.execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'fixture')",
            &[&PROJECT],
        )
        .await?;
        let old = LAUNCH.to_string();
        db.execute("INSERT INTO sessions (id, external_id, machine_id, project_id, source, session_type, status)
                    VALUES ($1, $2, $3, $4, 'claude', 'terminal', 'active')", &[&LAUNCH, &old, &HUB, &PROJECT]).await?;
        drop(db);
        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(&pool, &status, None, HUB);
        let observed = EXTERNAL.to_string();
        assert!(
            rows.bind_launch(HookLaunchBinding {
                session_id: LAUNCH,
                scope: HookMutationScope {
                    machine_id: HUB,
                    project_id: PROJECT
                },
                source: "claude",
                kind: HookLaunchRowKind::Terminal,
                expected_external_id: &old,
                observed_external_id: &observed,
            })
            .await?
        );

        // The admission port returns the row read before the successful launch CAS.
        let mut delivery = start(SessionSource::Claude, "startup");
        let ports = Script::local([
            succeeds(Call::Enrich(None), json!({"verified_owner": LAUNCH})),
            miss(Call::Get(EXTERNAL)),
            succeeds(Call::Get(LAUNCH), row(LAUNCH, LAUNCH, "active")),
            miss(Call::Bind(LAUNCH)),
        ]);
        let StartDisposition::PreCreated(admitted) =
            admit_session_start(&mut delivery, &ports).await?
        else {
            anyhow::bail!("the verified launch was not admitted")
        };
        let home = tempfile::tempdir()?;
        let folders = TranscriptFolders::new(home.path(), None);
        let owner = NativeStartRows {
            pool: &pool,
            rows: &rows,
            transcript_folders: &folders,
        };
        let scope = LifecycleScope {
            machine: HUB,
            project: PROJECT,
            verified_precreated: Some(LAUNCH),
            verified_resume: None,
            verified_compact: None,
        };
        let id = owner
            .write(
                &delivery,
                &scope,
                SessionStartWrite::Refresh(&admitted),
                None,
                HookRegistration {
                    external_id: &observed,
                    source: "claude",
                    project_id: Some(PROJECT),
                    machine_id: Some(HUB),
                    parent: RegistrationParent::Infer,
                    transcript_path: None,
                    git_branch: None,
                    project_path: None,
                    terminal_context: None,
                    workflow_name: None,
                    agent_depth: 0,
                    sandbox_enabled: None,
                },
            )
            .await?;
        assert_eq!(
            id,
            Some(LAUNCH),
            "materialization must recheck the settled launch ID"
        );
        assert_eq!(admitted.external_id, observed);
        Ok(())
    })
}

#[tokio::test]
async fn compact_lookup_error_yields_no_compact_witness() -> Result<(), HandlerError> {
    for (reply, expected) in [
        (Err(fault("compact row unavailable")), false),
        (Ok(Value::Null), false),
        (Ok(row(LAUNCH, EXTERNAL, "awaiting_handoff")), true),
    ] {
        let mut steps = fresh_miss();
        steps.truncate(5);
        steps[4] = succeeds(
            exact(StartRowKind::Terminal),
            row(LAUNCH, EXTERNAL, "awaiting_handoff"),
        );
        steps.push((Call::Compact(Some(LAUNCH)), reply));
        let ports = Script::local(steps);
        let (disposition, verified) = admit_session_start_with_compact_witness(
            &mut start(SessionSource::Claude, "compact"),
            &ports,
        )
        .await?;
        assert!(matches!(disposition, StartDisposition::Materialize {
            mode: StartMode::Compact, row: Some(row), ..
        } if row.id == LAUNCH));
        assert_eq!(
            verified, expected,
            "only a canonical compact match grants proof"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_scoped_web_chat_row_bypasses_terminal_selection() {
    let mut lookup = row(LAUNCH, EXTERNAL, "active");
    lookup["kind"] = json!("web_chat");
    assert_admission!(
        Script::local([
            succeeds(Call::Enrich(None), json!({"verified_owner":LAUNCH})),
            miss(Call::Get(EXTERNAL)),
            miss(Call::Get(LAUNCH)),
            succeeds(Call::Project, json!(PROJECT)),
            succeeds(exact(StartRowKind::WebChat), lookup.clone()),
        ]),
        &mut start(SessionSource::Claude, "startup"),
        Ok(StartDisposition::PreCreated(to_row(lookup).unwrap())),
    );
}

#[tokio::test]
async fn project_skip_and_failure_never_read_scoped_rows() {
    let error = fault("fixture project resolver failed");
    for (result, expected) in [
        (Ok(Value::Null), Ok(StartDisposition::Skip)),
        (Err(error.clone()), Err(error)),
    ] {
        assert_admission!(
            Script::local([
                succeeds(Call::Enrich(None), json!({})),
                miss(Call::Get(EXTERNAL)),
                (Call::Project, result),
            ]),
            &mut start(SessionSource::Claude, "startup"),
            expected
        );
    }
}

#[tokio::test]
async fn fallback_project_resolution_discards_conflicting_payload_project() {
    let mut event = start(SessionSource::Claude, "startup");
    event.project_id = Some(FOREIGN.to_string());
    event.data.insert("project_id".into(), json!(OTHER_PROJECT));
    let mut steps = fresh_miss();
    steps.push(miss(Call::Mark(StartMode::Startup)));
    assert_admission!(
        Script::local(steps),
        &mut event,
        Ok(StartDisposition::Defer)
    );
    assert_eq!(
        event.project_id.as_deref(),
        Some(PROJECT.to_string().as_str())
    );
    assert_eq!(event.data.get("project_id"), Some(&json!(PROJECT)));
}

#[tokio::test]
async fn lookup_failure_and_deferred_write_failure_follow_fail_open_order() {
    assert_admission!(
        Script::local([
            succeeds(Call::Enrich(None), json!({})),
            (Call::Get(EXTERNAL), Err(fault("pre-created lookup"))),
            succeeds(Call::Project, json!(PROJECT)),
            (exact(StartRowKind::WebChat), Err(fault("web-chat lookup"))),
            (exact(StartRowKind::Terminal), Err(fault("terminal lookup"))),
            (Call::Mark(StartMode::Startup), Err(fault("startup mark"))),
        ]),
        &mut start(SessionSource::Claude, "startup"),
        Ok(StartDisposition::Defer),
    );

    let mut steps = fresh_miss();
    let across = steps.last_mut().unwrap();
    across.1 = Err(fault("cross-project terminal lookup"));
    steps.push(miss(Call::Mark(StartMode::Startup)));
    assert_admission!(
        Script::local(steps),
        &mut start(SessionSource::Claude, "startup"),
        Ok(StartDisposition::Defer),
    );
}

#[tokio::test]
async fn foreign_machine_rows_cannot_authorize_a_local_start() {
    let mut foreign = row(LAUNCH, EXTERNAL, "active");
    foreign["machine_id"] = json!(FOREIGN);
    let mut steps = fresh_miss();
    steps[1] = succeeds(Call::Get(EXTERNAL), foreign.clone());
    steps[3] = succeeds(exact(StartRowKind::WebChat), foreign.clone());
    steps[4] = succeeds(exact(StartRowKind::Terminal), foreign.clone());
    steps[5] = succeeds(Call::Across(EXTERNAL.to_string()), foreign);
    steps.push(miss(Call::Mark(StartMode::Startup)));
    assert_admission!(
        Script::local(steps),
        &mut start(SessionSource::Claude, "startup"),
        Ok(StartDisposition::Defer),
    );
}

#[tokio::test]
async fn same_machine_foreign_provider_cannot_precreate_or_bind_launch() {
    let mut other_provider = row(LAUNCH, EXTERNAL, "active");
    other_provider["source"] = json!("codex");
    let mut steps = fresh_miss();
    steps[0] = succeeds(Call::Enrich(None), json!({"verified_owner":LAUNCH}));
    let mut direct = other_provider.clone();
    direct["id"] = json!(EXTERNAL);
    steps[1] = succeeds(Call::Get(EXTERNAL), direct);
    steps.insert(2, succeeds(Call::Get(LAUNCH), other_provider.clone()));
    steps.push(succeeds(Call::Get(LAUNCH), other_provider));
    steps.push(miss(Call::Mark(StartMode::Startup)));
    assert_admission!(
        Script::local(steps),
        &mut start(SessionSource::Claude, "startup"),
        Ok(StartDisposition::Defer),
    );
}

#[tokio::test]
async fn clear_ignores_raw_hints_and_same_machine_foreign_provider_predecessors() {
    for verified_hint in [false, true] {
        let mut event = start(SessionSource::Claude, "clear");
        event.data.insert(
            "terminal_context".into(),
            json!({"gobby_session_id":LAUNCH}),
        );
        let context = if verified_hint {
            json!({"verified_owner":LAUNCH})
        } else {
            json!({})
        };
        let mut steps = vec![
            succeeds(Call::Enrich(None), context),
            succeeds(Call::Project, json!(PROJECT)),
        ];
        if verified_hint {
            let mut other_provider = row(LAUNCH, LAUNCH, "active");
            other_provider["source"] = json!("codex");
            steps.push(succeeds(Call::Get(LAUNCH), other_provider));
        }
        assert_admission!(
            Script::local(steps),
            &mut event,
            Ok(StartDisposition::Materialize {
                mode: StartMode::Clear,
                row: None,
                clear_owner: None,
            }),
        );
    }
}

#[tokio::test]
async fn terminal_row_selection_distinguishes_exact_and_project_drift() {
    let mut drifted = row(LAUNCH, EXTERNAL, "active");
    drifted["project_id"] = json!(OTHER_PROJECT);
    for (across, found) in [(false, row(LAUNCH, EXTERNAL, "expired")), (true, drifted)] {
        let mut steps = fresh_miss();
        if across {
            steps[0] = succeeds(Call::Enrich(None), json!({"verified_owner":LAUNCH}));
            steps[5] = succeeds(Call::Across(EXTERNAL.to_string()), found.clone());
            steps[2] = succeeds(Call::Get(LAUNCH), found.clone());
        } else {
            steps.pop();
            steps[4] = succeeds(exact(StartRowKind::Terminal), found.clone());
        }
        let mut ports = Script::local(steps);
        if across {
            ports.resolved_project = Some(PROJECT);
        }
        assert_admission!(
            ports,
            &mut start(SessionSource::Claude, "startup"),
            Ok(StartDisposition::Materialize {
                mode: StartMode::Startup,
                row: to_row(found),
                clear_owner: None,
            }),
        );
    }
}

#[tokio::test]
async fn same_machine_and_provider_do_not_prove_direct_or_drifted_identity() {
    let mut event = start(SessionSource::Claude, "startup");
    event.data.insert(
        "terminal_context".into(),
        json!({"gobby_session_id":EXTERNAL}),
    );
    let mut foreign = row(EXTERNAL, EXTERNAL, "active");
    foreign["project_id"] = json!(OTHER_PROJECT);
    let mut steps = fresh_miss();
    steps[0] = succeeds(Call::Enrich(None), json!({"gobby_session_id":EXTERNAL}));
    steps[1] = succeeds(Call::Get(EXTERNAL), foreign.clone());
    steps[5] = succeeds(Call::Across(EXTERNAL.to_string()), foreign);
    steps.push(miss(Call::Mark(StartMode::Startup)));
    assert_admission!(
        Script::local(steps),
        &mut event,
        Ok(StartDisposition::Defer)
    );
}

#[tokio::test]
async fn compact_refusal_and_missing_row_keep_their_distinct_outcomes() {
    let reason = "fixture compact identity is ambiguous";
    let mut refusal = fresh_miss();
    refusal.push(succeeds(Call::Compact(None), json!({"refuse":reason})));
    assert_admission!(
        Script::local(refusal),
        &mut start(SessionSource::Claude, "compact"),
        Ok(StartDisposition::Refuse(reason.into())),
    );

    let mut missing = fresh_miss();
    missing.push(miss(Call::Compact(None)));
    assert_admission!(
        Script::local(missing),
        &mut start(SessionSource::Claude, "compact"),
        Ok(StartDisposition::Defer),
    );
}

#[tokio::test]
async fn missing_compact_row_warns_and_defers_as_startup() {
    struct Capture(std::sync::Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut missing = fresh_miss();
    missing.push(miss(Call::Compact(None)));
    let mut event = start(SessionSource::Claude, "compact");
    let log = std::sync::Arc::new(Mutex::new(Vec::<u8>::new()));
    let capture = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || Capture(capture.clone()))
        .finish();
    {
        let _subscriber = tracing::subscriber::set_default(subscriber);
        assert_admission!(
            Script::local(missing),
            &mut event,
            Ok(StartDisposition::Defer),
        );
    }
    assert_eq!(event.data["source"], "startup");
    let bytes = log.lock().unwrap();
    let log = std::str::from_utf8(&bytes).unwrap();
    let warnings: Vec<_> = log.lines().filter(|line| line.contains("WARN")).collect();
    assert_eq!(warnings.len(), 1, "{log}");
    assert!(warnings[0].contains("Compact restart found no persisted session"));
    assert!(warnings[0].contains(&EXTERNAL.to_string()));
}

#[tokio::test]
async fn expired_resume_and_canonical_compact_reach_materialization() {
    let known = row(EXTERNAL, EXTERNAL, "expired");
    for (compact_result, mode, row) in [
        (Value::Null, StartMode::Resume, known.clone()),
        (
            row(LAUNCH, FOREIGN, "awaiting_handoff"),
            StartMode::Compact,
            row(LAUNCH, FOREIGN, "awaiting_handoff"),
        ),
    ] {
        let mut steps = fresh_miss();
        steps[1] = succeeds(Call::Get(EXTERNAL), known.clone());
        steps[4] = succeeds(exact(StartRowKind::Terminal), known.clone());
        steps[5] = succeeds(Call::Compact(Some(EXTERNAL)), compact_result);
        assert_admission!(
            Script::local(steps),
            &mut start(SessionSource::Claude, "resume"),
            Ok(StartDisposition::Materialize {
                mode,
                row: to_row(row),
                clear_owner: None,
            }),
        );
    }
}

#[tokio::test]
async fn fresh_session_drops_inherited_launch_authority() {
    let mut event = start(SessionSource::Claude, "new");
    event
        .metadata
        .insert("_parent_session_id".into(), json!(LAUNCH));
    event
        .metadata
        .insert("_task_title".into(), json!("fixture"));
    event.task_id = Some(LAUNCH.to_string());
    event.data.insert("parent_session_id".into(), json!(LAUNCH));
    event.data.insert("workflow_name".into(), json!("fixture"));
    let mut steps = fresh_miss();
    steps.push(miss(Call::Mark(StartMode::New)));
    assert_admission!(
        Script::local(steps),
        &mut event,
        Ok(StartDisposition::Defer)
    );
    assert!(!event.metadata.contains_key("_parent_session_id"));
    assert!(!event.metadata.contains_key("_task_title"));
    assert!(event.task_id.is_none());
    assert!(!event.data.contains_key("parent_session_id"));
    assert!(!event.data.contains_key("workflow_name"));
}

#[tokio::test]
async fn codex_clear_checks_seat_and_managed_predecessor_before_any_successor() {
    let seat = ClearSeat {
        thread_id: Some(EXTERNAL.to_string()),
        owner: Some(LAUNCH),
        origin: Some("fixture".into()),
    };
    let mut predecessor = row(LAUNCH, LAUNCH, "active");
    predecessor["source"] = json!("codex");
    assert_admission!(
        Script::local([
            succeeds(
                Call::SearchClearSeat,
                json!({
                    "thread_id":EXTERNAL, "owner":LAUNCH, "origin":"fixture",
                }),
            ),
            succeeds(Call::Enrich(Some(seat)), json!({"verified_owner":LAUNCH})),
            succeeds(Call::Project, json!(PROJECT)),
            succeeds(Call::Get(LAUNCH), predecessor),
            succeeds(Call::StopClear(LAUNCH), json!(true)),
        ]),
        &mut start(SessionSource::Codex, "clear"),
        Ok(StartDisposition::Refuse(
            "Clear ends this spawned agent run.".into(),
        )),
    );
}

#[tokio::test]
async fn operator_clear_passes_the_owned_predecessor_to_materialization() {
    let predecessor = row(LAUNCH, LAUNCH, "active");
    assert_admission!(
        Script::local([
            succeeds(Call::Enrich(None), json!({"verified_owner":LAUNCH})),
            succeeds(Call::Project, json!(PROJECT)),
            succeeds(Call::Get(LAUNCH), predecessor.clone()),
            succeeds(Call::StopClear(LAUNCH), json!(false)),
        ]),
        &mut start(SessionSource::Claude, "clear"),
        Ok(StartDisposition::Materialize {
            mode: StartMode::Clear,
            row: None,
            clear_owner: to_row(predecessor),
        }),
    );
}

#[tokio::test]
async fn remote_start_without_owned_row_has_no_local_effects() {
    let mut ports = Script::local([]);
    ports.scope = EpochScope::Remote(FOREIGN);
    let mut event = start(SessionSource::Claude, "startup");
    event.machine_id = Some(FOREIGN.to_string());
    assert_admission!(ports, &mut event, Ok(StartDisposition::Skip));
}

/// The collaborators a resolved, verified resume never calls, and the owner it verifies.
struct VerifiedLaunch;

impl super::native::StartAuthority for VerifiedLaunch {
    fn search_clear_seat<'a>(
        &'a self,
        _: &'a HookEvent,
    ) -> BoxFut<'a, Result<ClearSeat, HandlerError>> {
        unreachable!("a resume searches no clear seat")
    }

    fn enrich_terminal<'a>(
        &'a self,
        _: &'a HookEvent,
        _: Option<&'a ClearSeat>,
    ) -> BoxFut<'a, StartTerminal> {
        Box::pin(async {
            StartTerminal {
                context: Map::new(),
                verified_owner: Some(LAUNCH),
            }
        })
    }
}

type ProjectRead<'a, T> = BoxFut<'a, Result<T, gobby_ingress::pipeline::DispatchError>>;

impl gobby_ingress::pipeline::project::ProjectReads for VerifiedLaunch {
    fn by_session_id<'a>(
        &'a self,
        _: &'a str,
    ) -> ProjectRead<'a, Option<gobby_ingress::pipeline::project::ProjectSession>> {
        unreachable!("the project is resolved")
    }

    fn cached_session<'a>(
        &'a self,
        _: &'a HookEvent,
    ) -> ProjectRead<'a, Option<gobby_ingress::pipeline::project::ProjectSession>> {
        unreachable!("the project is resolved")
    }

    fn active_session<'a>(
        &'a self,
        _: &'a HookEvent,
    ) -> ProjectRead<'a, Option<gobby_ingress::pipeline::project::ProjectSession>> {
        unreachable!("the project is resolved")
    }

    fn recover_session<'a>(
        &'a self,
        _: &'a HookEvent,
    ) -> ProjectRead<'a, Option<gobby_ingress::pipeline::project::ProjectSession>> {
        unreachable!("the project is resolved")
    }

    fn checkouts<'a>(
        &'a self,
        _: &'a str,
    ) -> ProjectRead<'a, Vec<gobby_ingress::pipeline::project::ProjectCheckout>> {
        unreachable!("the project is resolved")
    }

    fn current_context(&self) -> ProjectRead<'_, Option<String>> {
        unreachable!("the project is resolved")
    }

    fn local_project<'a>(&'a self, _: Option<&'a str>) -> ProjectRead<'a, Option<String>> {
        unreachable!("the project is resolved")
    }
}

impl gobby_ingress::sessions::startup_deferral::StartupMarkWriter for VerifiedLaunch {
    fn record_mark<'a>(
        &'a self,
        _: gobby_ingress::sessions::coordinator::StartupKey<'a>,
    ) -> ProjectRead<'a, ()> {
        unreachable!("a resume defers no startup")
    }
}

/// RED: a newer row of another machine hides the verified launch's row, which sits in another
/// project, so the resume materializes without it.
#[test]
fn resume_finds_the_hubs_drifted_row_behind_a_newer_foreign_row() -> anyhow::Result<()> {
    use std::sync::Arc;

    use gobby_sessions::{hook_rows::HookRows, mutate::StatusSink};

    use super::native::NativeStartAdmission;
    use crate::hook_handlers::test_support::with_hook_database;

    with_hook_database(async |pool| {
        let user = Uuid::from_u128(207);
        let foreign_project = Uuid::from_u128(208);
        let foreign_row = Uuid::from_u128(209);
        let external = EXTERNAL.to_string();
        let db = pool.get().await?;
        db.execute("INSERT INTO users (id, email, name, password_hash) VALUES ($1, 'launch@example.invalid', 'Fixture', 'unused')", &[&user]).await?;
        db.execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $3), ($2, $3)",
            &[&HUB, &FOREIGN, &user],
        )
        .await?;
        db.execute(
            "INSERT INTO projects (id, name)
             VALUES ($1, 'fixture'), ($2, 'fixture-drifted'), ($3, 'fixture-foreign')",
            &[&PROJECT, &OTHER_PROJECT, &foreign_project],
        )
        .await?;
        db.execute(
            "INSERT INTO sessions (id, external_id, machine_id, project_id, source, session_type,
                                   status, updated_at)
             VALUES ($1, $3, $4, $5, 'claude', 'terminal', 'active', now()),
                    ($2, $3, $6, $7, 'claude', 'terminal', 'active', now() + interval '1 minute')",
            &[
                &LAUNCH,
                &foreign_row,
                &external,
                &HUB,
                &OTHER_PROJECT,
                &FOREIGN,
                &foreign_project,
            ],
        )
        .await?;
        drop(db);
        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(&pool, &status, None, HUB);
        let ports = NativeStartAdmission {
            scope: EpochScope::Local,
            hub_machine: HUB,
            resolved_project: Some(PROJECT),
            pool: &pool,
            rows: &rows,
            projects: &VerifiedLaunch,
            marks: &VerifiedLaunch,
            authority: &VerifiedLaunch,
            launch_binding: None,
        };
        let StartDisposition::Materialize { mode, row, .. } =
            admit_session_start(&mut start(SessionSource::Claude, "resume"), &ports).await?
        else {
            anyhow::bail!("the resume did not reach materialization")
        };
        assert_eq!(mode, StartMode::Resume);
        assert_eq!(row.map(|row| row.id), Some(LAUNCH));
        Ok(())
    })
}

#[test]
fn resume_does_not_infer_compact_from_a_stale_marker() -> anyhow::Result<()> {
    use std::sync::Arc;

    use gobby_sessions::{hook_rows::HookRows, mutate::StatusSink};

    use super::native::NativeStartAdmission;
    use crate::hook_handlers::test_support::with_hook_database;

    with_hook_database(async |pool| {
        let user = Uuid::from_u128(207);
        let external = EXTERNAL.to_string();
        let db = pool.get().await?;
        db.execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1, 'launch@example.invalid', 'Fixture', 'unused')",
            &[&user],
        )
        .await?;
        db.execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
            &[&HUB, &user],
        )
        .await?;
        db.execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'fixture')",
            &[&PROJECT],
        )
        .await?;
        db.execute(
            "INSERT INTO sessions (id, external_id, machine_id, project_id, source, session_type,
                                   status, updated_at)
             VALUES ($1, $2, $3, $4, 'claude', 'terminal', 'expired', now() - INTERVAL '23 hours')",
            &[&LAUNCH, &external, &HUB, &PROJECT],
        )
        .await?;
        db.execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
            &[&LAUNCH, &json!({"handoff_source": "compact"})],
        )
        .await?;
        drop(db);

        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(&pool, &status, None, HUB);
        let ports = NativeStartAdmission {
            scope: EpochScope::Local,
            hub_machine: HUB,
            resolved_project: Some(PROJECT),
            pool: &pool,
            rows: &rows,
            projects: &VerifiedLaunch,
            marks: &VerifiedLaunch,
            authority: &VerifiedLaunch,
            launch_binding: None,
        };
        let mut fresh = start(SessionSource::Claude, "resume");
        let (disposition, witness) = admit_session_start_verified(&mut fresh, &ports).await?;
        assert!(matches!(
            disposition,
            StartDisposition::Materialize { mode: StartMode::Compact, row: Some(row), clear_owner: None }
                if row.id == LAUNCH
        ));
        assert!(witness.is_some_and(|witness| witness.session_id == LAUNCH));

        pool.get()
            .await?
            .execute(
                "UPDATE sessions SET updated_at = now() - INTERVAL '25 hours' WHERE id = $1",
                &[&LAUNCH],
            )
            .await?;
        let mut stale = start(SessionSource::Claude, "resume");
        let (disposition, witness) = admit_session_start_verified(&mut stale, &ports).await?;
        assert!(
            matches!(
                disposition,
                StartDisposition::Materialize { mode: StartMode::Resume, row: Some(row), clear_owner: None }
                    if row.id == LAUNCH
            ),
            "stale marker must preserve the reported resume disposition"
        );
        assert!(witness.is_none());
        assert_eq!(stale.data["source"], "resume");
        Ok(())
    })
}
