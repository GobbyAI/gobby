//! Replay the TERM-1 handler recordings at the claim port, using the public
//! WebSocket bridge for signed browser admission.

use super::*;
use gobby_core::family::{
    ContextParts, DegradedServices, FramePublisher, PublishRefused, config_channel,
};
use gobby_terminals::inventory::{InventoryPage, InventoryQuery};
use gobby_terminals::turn_observer::OperatorWriteOutcome;
use gobby_terminals::ws::OperatorWrite;
use gobby_terminals::ws_protocol::TERMINAL_LIST_MAX_ENCODED_BYTES;
use serde::Deserialize;

const CORPUS_TERMINAL: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const CORPUS_ATTACHMENT: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
const CORPUS_PEER: &str = "dddddddd-0000-4000-8000-000000000001";
const CORPUS_EPOCH: &str = "00000000-0000-4000-8000-000000000000";
const PROJECT: &str = "33333333-3333-4333-8333-333333333333";

#[derive(Deserialize)]
struct Recording {
    name: String,
    frames: Vec<Value>,
    replies: Vec<Vec<String>>,
    #[serde(default)]
    peer_replies: Vec<Vec<String>>,
    op_calls: Vec<Value>,
}

macro_rules! recordings {
    ($($case:ident),+ $(,)?) => {$ (
        #[tokio::test]
        async fn $case() {
            let case: Recording = serde_json::from_str(include_str!(concat!(
                "../../../../../tests/contracts/terminal_ws_gaps/", stringify!($case), ".json"
            ))).expect("valid Python WebSocket recording");
            assert_eq!(case.name, stringify!($case));
            replay(case).await;
        }
    )+};
}

// focus_owned, focus_unowned (D105) and input_no_attachment already have
// direct witnesses. D84 tool differences and D106 agent-bearer attach scope
// have no recording in this corpus. D103's live lease admission is exercised
// by input_not_holder; the worker is never called for that refusal.
recordings!(
    attach_exited_row,
    attach_invalid_encoding,
    attach_machine_not_owned,
    attach_missing_terminal_id,
    attach_orphaned_row,
    attach_ownership_unavailable,
    attach_unknown_terminal,
    confined_input_refused,
    confined_list_other_project,
    create_invalid_dimensions,
    create_manager_unavailable,
    create_runtime_unavailable,
    detach_unowned,
    input_not_holder,
    input_unowned,
    kill_host_refusal,
    kill_not_live,
    list_first_page,
    list_invalid_cursor,
    list_invalid_states,
    list_next_page,
    list_no_manager,
    list_not_owned,
    list_page_too_large,
    list_states_match,
    paste_unowned,
    release_control_not_holder,
    release_control_unowned,
    resize_invalid_dimensions,
    resize_unowned,
    scroll_offset_unowned,
    take_control_held,
    take_control_takeover,
    take_control_unowned,
    theme_not_relayed,
    theme_unowned,
    viewport_invalid_dimensions,
    viewport_unowned,
);

struct Effects {
    base: FixtureEffects,
    rows: Vec<Terminal>,
    missing_runtime: bool,
    refuse_kill: bool,
    create_ports: AtomicUsize,
    spawns: AtomicUsize,
    host_calls: AtomicUsize,
    writes: AtomicUsize,
    ownership_reads: AtomicUsize,
    inventory_reads: AtomicUsize,
}

impl Effects {
    async fn new(case: &str) -> Self {
        let owner = match case {
            "attach_machine_not_owned" | "list_not_owned" => Ok(Some(Uuid::from_u128(9))),
            "attach_ownership_unavailable" => Err(EffectUnavailable),
            _ => Ok(Some(OWNER)),
        };
        let base = FixtureEffects::new(owner);
        let mut row = base.terminal(TERMINAL).await.unwrap().unwrap();
        row.project_id = PROJECT.parse().unwrap();
        row.title = Some("sess".into());
        row.created_at = "2026-01-01T00:00:00+00:00".parse().unwrap();
        row.updated_at = row.created_at;
        row.state = match case {
            "attach_exited_row" | "kill_not_live" => State::Exited,
            "attach_orphaned_row" => State::Orphaned,
            _ => State::Live,
        };
        if case == "list_page_too_large" {
            row.title = Some("x".repeat(TERMINAL_LIST_MAX_ENCODED_BYTES + 1));
        }
        let mut rows = vec![row.clone()];
        if matches!(
            case,
            "list_first_page" | "list_next_page" | "list_states_match"
        ) {
            // Keep the corpus IDs on inventory rows because the cursor embeds an ID.
            rows[0].id = CORPUS_TERMINAL.parse().unwrap();
            let mut second = row.clone();
            second.id = "0b5f0000-0000-4000-8000-0000000000b2".parse().unwrap();
            second.created_at += chrono::TimeDelta::seconds(1);
            rows.push(second);
            row.id = "0b5f0000-0000-4000-8000-0000000000c3".parse().unwrap();
            row.state = State::Exited;
            row.created_at += chrono::TimeDelta::seconds(2);
            rows.push(row);
        }
        Self {
            base,
            rows,
            missing_runtime: case == "create_runtime_unavailable",
            refuse_kill: case == "kill_host_refusal",
            create_ports: AtomicUsize::new(0),
            spawns: AtomicUsize::new(0),
            host_calls: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
            ownership_reads: AtomicUsize::new(0),
            inventory_reads: AtomicUsize::new(0),
        }
    }

    fn host(&self) {
        self.host_calls.fetch_add(1, Ordering::Relaxed);
    }
}

impl TerminalEffects for Effects {
    fn terminal(&self, id: Uuid) -> BoxFuture<'_, Result<Option<Terminal>, EffectUnavailable>> {
        Box::pin(async move { Ok(self.rows.iter().find(|row| row.id == id).cloned()) })
    }

    fn machine_owner(
        &self,
        machine: Uuid,
    ) -> BoxFuture<'_, Result<Option<Uuid>, EffectUnavailable>> {
        self.ownership_reads.fetch_add(1, Ordering::Relaxed);
        self.base.machine_owner(machine)
    }

    fn locate<'a>(&'a self, row: &'a Terminal) -> BoxFuture<'a, Result<Locator, AttachFailure>> {
        self.host();
        self.base.locate(row)
    }

    fn open<'a>(
        &'a self,
        _: &'a Locator,
        _: RenderEncoding,
    ) -> BoxFuture<'a, Result<Box<dyn FrameStream>, AttachFailure>> {
        self.host();
        Box::pin(async { Err(AttachFailure::ProxyUnavailable) })
    }

    fn history<'a>(
        &'a self,
        _: &'a Terminal,
    ) -> BoxFuture<'a, Result<Snapshot, EffectUnavailable>> {
        self.host();
        Box::pin(async { Err(EffectUnavailable) })
    }

    fn create(&self, _: CreateTerminal) -> BoxFuture<'_, CreateOutcome> {
        self.create_ports.fetch_add(1, Ordering::Relaxed);
        // The effects port stands in for the runtime resolver. A missing runtime
        // returns a structured refusal before reaching the spawn counter.
        let (code, reason) = if self.missing_runtime {
            ("runtime_unavailable", "synthetic runtime missing")
        } else {
            self.spawns.fetch_add(1, Ordering::Relaxed);
            ("unexpected_spawn", "replay reached spawn")
        };
        Box::pin(async move {
            CreateOutcome {
                terminal_id: None,
                success: false,
                error: Some(code.into()),
                error_detail: Some(reason.into()),
            }
        })
    }

    fn kill<'a>(&'a self, _: &'a Terminal) -> BoxFuture<'a, Result<bool, String>> {
        self.host();
        Box::pin(async {
            if self.refuse_kill {
                Err("synthetic host refusal".into())
            } else {
                Ok(false)
            }
        })
    }

    fn operator_write<'a>(
        &'a self,
        _: &'a tokio::sync::OwnedMutexGuard<()>,
        _: &'a Terminal,
        _: &'a OperatorWrite,
    ) -> BoxFuture<'a, Result<OperatorWriteOutcome, EffectUnavailable>> {
        self.writes.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { Err(EffectUnavailable) })
    }

    fn resize<'a>(
        &'a self,
        _: &'a Terminal,
        _: u16,
        _: u16,
    ) -> BoxFuture<'a, Result<(), EffectUnavailable>> {
        self.host();
        Box::pin(async { Err(EffectUnavailable) })
    }

    fn inventory(
        &self,
        query: InventoryQuery,
    ) -> BoxFuture<'_, Result<InventoryPage, EffectUnavailable>> {
        self.inventory_reads.fetch_add(1, Ordering::Relaxed);
        Box::pin(async move {
            let mut matching = self.rows.iter().filter(|row| {
                row.machine_id == query.machine
                    && query.states.contains(&row.state)
                    && query
                        .projects
                        .as_ref()
                        .is_none_or(|projects| projects.contains(&row.project_id))
                    && query
                        .before
                        .is_none_or(|before| (row.created_at, row.id) > before)
            });
            let rows = matching.by_ref().take(query.limit).cloned().collect();
            Ok(InventoryPage {
                rows,
                has_more: matching.next().is_some(),
            })
        })
    }
}

#[derive(Default)]
struct Published(AtomicUsize);

impl FramePublisher for Published {
    fn publish_frames(&self, _: &Value, _: Vec<String>) -> Result<(), PublishRefused> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

fn case_context(
    effects: Arc<Effects>,
    published: Arc<Published>,
    missing_manager: bool,
    home: std::path::PathBuf,
) -> (Arc<FamilyContext>, Option<Arc<TerminalLease>>) {
    let handle = TerminalHandle::default();
    let lease = (!missing_manager).then(|| TerminalLease::new(effects));
    if let Some(lease) = &lease {
        handle.bind(Arc::clone(lease));
    }
    let mut extensions = Extensions::new();
    extensions.insert(handle);
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let context = Arc::new(FamilyContext::new(ContextParts {
        publisher: published,
        backend: None,
        lease: None,
        budget: None,
        serve_pool: None,
        config,
        home,
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions,
    }));
    (context, lease)
}

async fn replay(case: Recording) {
    assert!(
        case.op_calls.is_empty(),
        "unexpected workspace operation in {}",
        case.name
    );
    assert_eq!(case.frames.len(), case.replies.len());
    assert!(case.peer_replies.is_empty() || case.frames.len() == case.peer_replies.len());
    let effects = Arc::new(Effects::new(&case.name).await);
    let published = Arc::new(Published::default());
    let home = tempfile::tempdir().expect("isolated inventory home");
    tokio::fs::write(home.path().join("machine_id"), MACHINE.to_string())
        .await
        .expect("isolated machine identity");
    let (context, lease) = case_context(
        Arc::clone(&effects),
        Arc::clone(&published),
        matches!(
            case.name.as_str(),
            "create_manager_unavailable" | "list_no_manager"
        ),
        home.path().to_owned(),
    );
    let before = effects.host_calls.load(Ordering::Relaxed);
    let (host_baseline, replies_match) = if case.name.starts_with("confined_") {
        (before, replay_browser(&case, context).await)
    } else {
        replay_claim(&case, context, &effects, lease.as_deref()).await
    };
    assert_eq!(
        effects.host_calls.load(Ordering::Relaxed) - host_baseline,
        usize::from(effects.refuse_kill),
        "host effects"
    );
    assert_eq!(effects.writes.load(Ordering::Relaxed), 0, "operator writes");
    assert_eq!(effects.spawns.load(Ordering::Relaxed), 0, "host spawns");
    assert_eq!(
        effects.create_ports.load(Ordering::Relaxed),
        usize::from(effects.missing_runtime),
        "runtime resolution calls"
    );
    assert_eq!(
        published.0.load(Ordering::Relaxed),
        0,
        "lifecycle publication"
    );
    if matches!(
        case.name.as_str(),
        "list_not_owned" | "list_no_manager" | "confined_list_other_project"
    ) {
        assert_eq!(
            effects.inventory_reads.load(Ordering::Relaxed),
            0,
            "inventory reached through a denied request"
        );
    }
    if case.name == "list_not_owned" {
        assert_eq!(
            effects.ownership_reads.load(Ordering::Relaxed),
            1,
            "foreign owner lookup"
        );
    }
    if matches!(
        case.name.as_str(),
        "list_first_page" | "list_next_page" | "list_states_match" | "list_page_too_large"
    ) {
        assert_eq!(
            effects.inventory_reads.load(Ordering::Relaxed),
            1,
            "recorded inventory query"
        );
    }
    if effects.refuse_kill {
        assert_eq!(
            effects.terminal(TERMINAL).await.unwrap().unwrap().state,
            State::Live
        );
    }
    assert!(
        replies_match,
        "{} differs from the Python recording",
        case.name
    );
}

async fn replay_claim(
    case: &Recording,
    context: Arc<FamilyContext>,
    effects: &Effects,
    lease: Option<&TerminalLease>,
) -> (usize, bool) {
    let table = native_table(context);
    let (sender, mut sender_frames) = fixture_connection(1);
    let (peer, mut peer_frames) = fixture_connection(2);
    connect_terminal(&table, &sender).await;
    connect_terminal(&table, &peer).await;
    let mut attachment = String::new();
    let mut peer_id = String::new();
    if case.name.ends_with("_unowned") {
        attachment = attach_direct(&table, &peer, &mut peer_frames).await;
    } else if matches!(
        case.name.as_str(),
        "take_control_held"
            | "take_control_takeover"
            | "release_control_not_holder"
            | "input_not_holder"
    ) {
        peer_id = attach_direct(&table, &peer, &mut peer_frames).await;
        attachment = attach_direct(&table, &sender, &mut sender_frames).await;
        assert_eq!(
            control(
                &table,
                &peer,
                &mut peer_frames,
                "terminal_take_control",
                &peer_id,
                false
            )
            .await["granted"],
            true
        );
    } else if matches!(
        case.name.as_str(),
        "resize_invalid_dimensions" | "viewport_invalid_dimensions" | "theme_not_relayed"
    ) {
        attachment = attach_direct(&table, &sender, &mut sender_frames).await;
    }
    assert!(
        sender_frames.try_recv().is_err(),
        "extra sender setup frame"
    );
    assert!(peer_frames.try_recv().is_err(), "extra peer setup frame");
    let baseline = effects.host_calls.load(Ordering::Relaxed);
    let verify_unchanged = effects.refuse_kill
        || case.name.ends_with("_unowned")
        || matches!(
            case.name.as_str(),
            "input_not_holder" | "release_control_not_holder" | "take_control_held"
        );
    let before = if verify_unchanged {
        let lease = lease.expect("refusal fixture bound a lease");
        Some((
            lease.registry().snapshot(TERMINAL).await,
            lease.inventory_snapshot(),
        ))
    } else {
        None
    };
    let epoch = lease.map(|lease| lease.registry().epoch().to_string());
    let mut equal = true;
    for (index, request) in case.frames.iter().enumerate() {
        let kind = match request["type"].as_str().unwrap() {
            "terminal_attach" => "terminal_attach",
            "terminal_create" => "terminal_create",
            "terminal_detach" => "terminal_detach",
            "terminal_input" => "terminal_input",
            "terminal_kill" => "terminal_kill",
            "terminal_list" => "terminal_list",
            "terminal_paste" => "terminal_paste",
            "terminal_release_control" => "terminal_release_control",
            "terminal_resize" => "terminal_resize",
            "terminal_set_scroll_offset" => "terminal_set_scroll_offset",
            "terminal_set_theme" => "terminal_set_theme",
            "terminal_set_viewport" => "terminal_set_viewport",
            "terminal_take_control" => "terminal_take_control",
            kind => panic!("unhandled recording type {kind}"),
        };
        let mut request = request.clone();
        if request["terminal_id"] == CORPUS_TERMINAL {
            request["terminal_id"] = json!(TERMINAL);
        }
        if request["attachment_id"] == CORPUS_ATTACHMENT {
            assert!(!attachment.is_empty());
            request["attachment_id"] = json!(attachment);
        }
        dispatch_claim(&table, &sender, kind, request).await;
        let expected_peer = case.peer_replies.get(index).map_or(&[][..], Vec::as_slice);
        for (side, frames, expected) in [
            ("sender", &mut sender_frames, case.replies[index].as_slice()),
            ("peer", &mut peer_frames, expected_peer),
        ] {
            let actual = std::iter::from_fn(|| frames.try_recv().ok())
                .map(|frame| {
                    let WsFrame::Text(text) = frame else {
                        panic!("unexpected non-text frame on {side}");
                    };
                    let mut value = serde_json::from_str(&text).unwrap();
                    normalize(&mut value, &attachment, &peer_id, epoch.as_deref());
                    value
                })
                .collect::<Vec<_>>();
            equal &= compare(case, side, index, &actual, expected);
        }
    }
    if let Some((registry, snapshot)) = before {
        let lease = lease.expect("refusal fixture bound a lease");
        assert_eq!(lease.registry().snapshot(TERMINAL).await, registry);
        assert_eq!(lease.inventory_snapshot(), snapshot);
        // Inspect the live attachments after the final recorded request. Closing
        // admission at this point leaves their state intact and returns the IDs.
        let mut actual: Vec<_> = lease
            .registry()
            .close_admission()
            .await
            .into_iter()
            .map(|token| token.id)
            .collect();
        let mut expected: Vec<_> = [attachment, peer_id]
            .into_iter()
            .filter(|id| !id.is_empty())
            .map(|id| Uuid::parse_str(&id).expect("wire attachment UUID"))
            .collect();
        actual.sort_unstable();
        expected.sort_unstable();
        assert_eq!(actual, expected, "refusal changed the live attachment set");
    }
    (baseline, equal)
}

async fn replay_browser(case: &Recording, context: Arc<FamilyContext>) -> bool {
    let browser = Arc::new(BrowserTestingRegistry::new());
    let token = browser.mint(
        &OWNER.to_string(),
        &AgentClaims {
            kind: "agent_run".into(),
            session_id: "terminal-fixture-session".into(),
            project_id: PROJECT.into(),
            machine_id: MACHINE.to_string(),
            agent_run_id: Some("terminal-recording-run".into()),
            managed_execution_id: None,
            iat: 0,
            exp: 0,
        },
    );
    let (mut bridge, _) = terminal_bridge_with(context, |state| {
        state.with_browser_testing(
            BrowserTestingOwner::Native,
            browser,
            Arc::new(LiveBrowserFixture),
        )
    })
    .await;
    let cookie = format!("gobby_session={token}");
    let welcome = r#"{"type":"welcome"}"#;
    let (mut public, mut leg) = bridge
        .open(&[("cookie", &cookie)], true, Some(welcome))
        .await;
    assert_eq!(public.text("bridged welcome").await, welcome);
    let mut equal = true;
    for (index, request) in case.frames.iter().enumerate() {
        public.send(Message::text(request.to_string())).await;
        let marker_text = r#"{"type":"heartbeat","tag":"terminal-recording-barrier"}"#;
        let marker = Message::text(marker_text);
        public.send(marker.clone()).await;
        assert_eq!(
            leg.next("only the barrier reaches the Python leg").await,
            marker
        );
        // The dispatcher queues a confinement refusal before forwarding the next
        // frame. Echo the barrier to collect every earlier public frame in order.
        leg.send(marker).await;
        let mut actual = Vec::new();
        loop {
            let text = public.text("confined refusal or echoed barrier").await;
            if text == marker_text {
                break;
            }
            actual.push(serde_json::from_str(&text).unwrap());
        }
        equal &= compare(case, "sender", index, &actual, &case.replies[index]);
        assert!(case.peer_replies.get(index).is_none_or(Vec::is_empty));
    }
    equal
}

fn normalize(value: &mut Value, attachment: &str, peer: &str, epoch: Option<&str>) {
    match value {
        Value::Object(object) => {
            for (key, value) in object {
                if key == "daemon_epoch" && epoch.is_some_and(|epoch| value.as_str() == Some(epoch))
                {
                    *value = json!(CORPUS_EPOCH);
                } else {
                    normalize(value, attachment, peer, epoch);
                }
            }
        }
        Value::Array(values) => {
            for value in values {
                normalize(value, attachment, peer, epoch);
            }
        }
        Value::String(text) if !attachment.is_empty() && text == attachment => {
            *text = CORPUS_ATTACHMENT.into()
        }
        Value::String(text) if !peer.is_empty() && text == peer => *text = CORPUS_PEER.into(),
        Value::String(text) if Uuid::parse_str(text).ok() == Some(TERMINAL) => {
            *text = CORPUS_TERMINAL.into()
        }
        _ => {}
    }
}

fn compare(
    case: &Recording,
    side: &str,
    index: usize,
    actual: &[Value],
    recorded: &[String],
) -> bool {
    let recorded: Vec<Value> = recorded
        .iter()
        .map(|frame| serde_json::from_str(frame).unwrap())
        .collect();
    let expected = match (case.name.as_str(), side, index) {
        // Accepted TERM-1 difference in docs/port/record.md. An unbound
        // native lease cannot supply a daemon epoch for the empty page.
        ("list_no_manager", "sender", 0) => vec![json!({
            "type": "terminal_list",
            "request_id": "r1",
            "items": [],
            "next_cursor": null,
            "snapshot": null,
        })],
        // Accepted TERM-1 difference in docs/port/record.md. Native uses the
        // failed-spawn envelope when runtime resolution returns a refusal.
        ("create_runtime_unavailable", "sender", 0) => vec![json!({
            "type": "terminal_create_result",
            "request_id": "r1",
            "success": false,
            "code": "runtime_unavailable",
            "reason": "synthetic runtime missing",
            "terminal_id": null,
            "backend": "native",
        })],
        _ => recorded.clone(),
    };
    if actual == expected {
        true
    } else {
        eprintln!("frame {index} {side}: expected {expected:?}, got {actual:?}");
        if expected != recorded {
            eprintln!("Python recording for the named difference: {recorded:?}");
        }
        false
    }
}
