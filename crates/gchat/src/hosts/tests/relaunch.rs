use super::*;
use crate::turn_hooks::TurnHooks;
use crate::turn_output::TurnNotifications;

#[path = "relaunch/turn_model.rs"]
mod turn_model;

#[derive(Default)]
struct Relaunch {
    fake: Arc<Fake>,
    needed: AtomicBool,
    fail_launch: AtomicBool,
    fail_start: AtomicBool,
    fail_cleanup: AtomicBool,
    clear_reply: Mutex<Option<Result<bool, &'static str>>>,
    cleared_external_id: Mutex<Option<String>>,
    activated_external_ids: Mutex<Vec<Option<String>>>,
    refuse_activation: AtomicBool,
    lose_activation_reply: AtomicBool,
    launches: Mutex<Vec<LaunchInput>>,
}

struct LaunchInput {
    row_model: Option<String>,
    row_mode: ChatMode,
    row_root: Option<PathBuf>,
    request_model: Option<String>,
    request_mode: Option<ChatMode>,
}

impl Relaunch {
    fn provider(&self) -> Provider {
        Provider("agy", self.fake.clone())
    }

    fn launch_count(&self) -> usize {
        self.launches.lock().unwrap().len()
    }

    fn calls_to(&self, name: &str) -> usize {
        self.fake
            .calls()
            .iter()
            .filter(|call| *call == name)
            .count()
    }
}

impl HostPorts for Relaunch {
    fn read<'a>(
        &'a self,
        conversation: &'a str,
        hint: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<StoredChat>, String>> {
        Box::pin(async move {
            Ok(self.fake.read(ID, hint).await?.map(|mut row| {
                if row.target.conversation_id == ID {
                    row.target.conversation_id = conversation.into();
                }
                row.cleared_external_id = self.cleared_external_id.lock().unwrap().clone();
                row
            }))
        })
    }

    fn launch<'a>(
        &'a self,
        provider: &'a str,
        request: &'a TurnRequest,
        row: &'a StoredChat,
    ) -> BoxFut<'a, Result<ProviderLaunch, String>> {
        Box::pin(async move {
            let launch = self.fake.launch(provider, request, row).await?;
            self.fake.record("launch");
            self.launches.lock().unwrap().push(LaunchInput {
                row_model: row.model.clone(),
                row_mode: row.config.mode,
                row_root: row.project_root.clone(),
                request_model: request.model.clone(),
                request_mode: request.live_config.as_ref().map(|config| config.mode),
            });
            if self.fail_launch.load(Ordering::SeqCst) {
                return Err(SECRET.into());
            }
            Ok(launch)
        })
    }

    fn activate<'a>(
        &'a self,
        target: &'a TurnIdentity,
        cleared_external_id: Option<&'a str>,
    ) -> BoxFut<'a, Result<bool, String>> {
        Box::pin(async move {
            self.activated_external_ids
                .lock()
                .unwrap()
                .push(cleared_external_id.map(str::to_owned));
            if self.refuse_activation.load(Ordering::SeqCst) {
                self.fake.record("activate");
                return Ok(false);
            }
            if self.lose_activation_reply.swap(false, Ordering::SeqCst) {
                self.fake.record("activate");
                *self.cleared_external_id.lock().unwrap() = None;
                return Err("activation reply lost".into());
            }
            self.fake.activate(target, cleared_external_id).await
        })
    }

    fn clear<'a>(&'a self, target: &'a TurnIdentity) -> BoxFut<'a, Result<bool, String>> {
        Box::pin(async move {
            assert_eq!(*target, super::target());
            self.fake.record("clear stored");
            self.clear_reply
                .lock()
                .unwrap()
                .unwrap_or(Ok(true))
                .map_err(str::to_owned)
        })
    }

    fn persist_approval<'a>(
        &'a self,
        target: &'a TurnIdentity,
        key: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        self.fake.persist_approval(target, key)
    }

    fn global_rules(&self) -> Option<Value> {
        self.fake.global_rules()
    }

    fn set_context_route<'a>(
        &'a self,
        target: &'a TurnIdentity,
        model: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        self.fake.set_context_route(target, model)
    }

    fn plan_timed_out<'a>(&'a self, target: &'a TurnIdentity) -> BoxFut<'a, Result<(), String>> {
        self.fake.plan_timed_out(target)
    }
}

impl ProviderHost for Relaunch {
    fn needs_new_launch(&self, _: &TurnIdentity) -> bool {
        self.needed.load(Ordering::SeqCst)
    }

    fn start<'a>(
        &'a self,
        request: &'a TurnRequest,
        launch: ProviderLaunch,
    ) -> BoxFut<'a, Result<TurnSession, String>> {
        Box::pin(async move {
            let result = self.provider().start(request, launch).await?;
            if self.fail_start.load(Ordering::SeqCst) {
                if self.fail_cleanup.load(Ordering::SeqCst) {
                    self.fake.stop_failed.store(true, Ordering::SeqCst);
                }
                return Err(SECRET.into());
            }
            self.needed.store(false, Ordering::SeqCst);
            Ok(result)
        })
    }

    fn stream<'a>(
        &'a self,
        request: &'a TurnRequest,
        output: &'a mut TurnOutput<'_>,
        callbacks: Callbacks,
    ) -> BoxFut<'a, Result<TurnCompletion, TurnStreamError>> {
        Box::pin(async move { self.provider().stream(request, output, callbacks).await })
    }

    fn interrupt<'a>(&'a self, target: &'a TurnIdentity) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            self.needed.store(true, Ordering::SeqCst);
            self.provider().interrupt(target).await
        })
    }

    fn switch_model<'a>(
        &'a self,
        target: &'a TurnIdentity,
        model: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            self.provider().switch_model(target, model).await?;
            self.needed.store(true, Ordering::SeqCst);
            Ok(())
        })
    }

    fn stop<'a>(&'a self, target: &'a TurnIdentity) -> BoxFut<'a, Result<StopOutcome, String>> {
        Box::pin(async move { self.provider().stop(target).await })
    }
}

fn rig() -> (Arc<Relaunch>, Rig) {
    let provider = Arc::new(Relaunch::default());
    let hosts = Arc::new(ChatHosts::with_providers(
        provider.clone(),
        HashMap::from([
            ("agy", provider.clone() as Arc<dyn ProviderHost>),
            (
                "claude",
                Arc::new(Provider("claude", provider.fake.clone())) as Arc<dyn ProviderHost>,
            ),
        ]),
    ));
    let rig = Rig::with_hosts(provider.fake.clone(), hosts);
    (provider, rig)
}

async fn prepare(rig: &Rig, provider: &str) -> Arc<Session> {
    let request = request(provider);
    rig.hosts.prepare(&request).await.unwrap();
    rig.hosts.session(&request.target).unwrap()
}

#[tokio::test]
async fn clear_persists_even_without_a_live_provider() {
    let (provider, rig) = rig();
    assert!(rig.hosts.session(&target()).is_none());

    rig.send("clear_chat", TURN).await;

    assert_eq!(provider.calls_to("clear stored"), 1);
    assert_eq!(provider.calls_to("stop"), 0);
    let frames = rig.frames();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["type"], "chat_cleared");
}

#[tokio::test]
async fn clear_writes_storage_only_after_a_confirmed_stop() {
    for stop_failed in [false, true] {
        let (provider, rig) = rig();
        prepare(&rig, "agy").await;
        rig.fake.stop_failed.store(stop_failed, Ordering::SeqCst);

        rig.send("clear_chat", TURN).await;

        let calls = rig.fake.calls();
        let stop = calls.iter().position(|call| call == "stop").unwrap();
        let clear = calls.iter().position(|call| call == "clear stored");
        let frames = rig.frames();
        assert_eq!(frames.len(), 1);
        if stop_failed {
            assert_eq!(clear, None);
            assert_eq!(frames[0]["type"], "error");
        } else {
            assert!(clear.is_some_and(|index| index > stop));
            assert_eq!(provider.calls_to("clear stored"), 1);
            assert_eq!(frames[0]["type"], "chat_cleared");
        }
    }
}

#[tokio::test]
async fn clear_storage_error_or_refusal_emits_one_error_frame() {
    for reply in [Ok(false), Err(UNAVAILABLE)] {
        let (provider, rig) = rig();
        *provider.clear_reply.lock().unwrap() = Some(reply);

        rig.send("clear_chat", TURN).await;

        assert_eq!(provider.calls_to("clear stored"), 1);
        let frames = rig.frames();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "error");
    }
}

#[tokio::test]
async fn active_cleared_chat_activates_with_the_prepared_id_before_streaming() {
    let (provider, rig) = rig();
    let request = request("agy");
    let cleared_id = "stored-provider-id";
    *provider.cleared_external_id.lock().unwrap() = Some(cleared_id.into());
    let started = rig.hosts.prepare(&request).await.unwrap();

    assert!(stream_prepared(&rig, &request, &started).await.is_ok());

    assert_eq!(
        provider.activated_external_ids.lock().unwrap().as_slice(),
        &[Some(cleared_id.to_owned())]
    );
    assert!(
        rig.fake
            .calls()
            .ends_with(&["activate".into(), "stream first".into()])
    );
}

#[tokio::test]
async fn preparing_a_cleared_chat_ignores_stored_tool_approvals() {
    let (provider, rig) = rig();
    let request = request("agy");
    *provider.cleared_external_id.lock().unwrap() = Some("stored-provider-id".into());

    rig.hosts.prepare(&request).await.unwrap();

    assert!(rig.hosts.session(&request.target).is_some());
    assert!(
        rig.hosts
            .tool_policy(&request.target)
            .approved_tools
            .is_empty()
    );
}

#[tokio::test]
async fn refused_cleared_activation_stops_and_discards_the_provider_without_streaming() {
    let (provider, rig) = rig();
    let request = request("agy");
    let cleared_id = "stored-provider-id";
    *provider.cleared_external_id.lock().unwrap() = Some(cleared_id.into());
    provider.refuse_activation.store(true, Ordering::SeqCst);
    let started = rig.hosts.prepare(&request).await.unwrap();

    let refused = stream_prepared(&rig, &request, &started).await;

    assert!(matches!(refused, Err(TurnStreamError::Internal)));
    assert_eq!(
        provider.activated_external_ids.lock().unwrap().as_slice(),
        &[Some(cleared_id.to_owned())]
    );
    assert_eq!(provider.calls_to("stream first"), 0);
    assert_eq!(provider.calls_to("stop"), 1);
    assert!(rig.hosts.session(&request.target).is_none());
}

#[tokio::test]
async fn lost_activation_reply_discards_provider_and_next_turn_starts_fresh() {
    let (provider, rig) = rig();
    let request = request("agy");
    let cleared_id = "stored-provider-id";
    *provider.cleared_external_id.lock().unwrap() = Some(cleared_id.into());
    provider.lose_activation_reply.store(true, Ordering::SeqCst);
    let started = rig.hosts.prepare(&request).await.unwrap();

    let refused = stream_prepared(&rig, &request, &started).await;

    assert!(matches!(refused, Err(TurnStreamError::Internal)));
    assert_eq!(provider.calls_to("stream first"), 0);
    assert_eq!(provider.calls_to("stop"), 1);
    assert!(rig.hosts.session(&request.target).is_none());

    let restarted = rig.hosts.prepare(&request).await.unwrap();
    assert!(stream_prepared(&rig, &request, &restarted).await.is_ok());
    assert_eq!(provider.launch_count(), 2);
    assert_eq!(provider.calls_to("stream first"), 1);
    assert_eq!(
        provider.activated_external_ids.lock().unwrap().as_slice(),
        &[Some(cleared_id.to_owned())]
    );
}

#[tokio::test]
async fn refused_uncleared_activation_stops_and_discards_the_provider_without_streaming() {
    let (provider, rig) = rig();
    let request = request("agy");
    rig.fake.ended.store(true, Ordering::SeqCst);
    provider.refuse_activation.store(true, Ordering::SeqCst);
    let started = rig.hosts.prepare(&request).await.unwrap();

    let refused = stream_prepared(&rig, &request, &started).await;

    assert!(matches!(refused, Err(TurnStreamError::Internal)));
    assert_eq!(
        provider.activated_external_ids.lock().unwrap().as_slice(),
        &[None]
    );
    assert_eq!(provider.calls_to("stream first"), 0);
    assert_eq!(provider.calls_to("stop"), 1);
    assert!(rig.hosts.session(&request.target).is_none());
}

#[tokio::test]
async fn active_uncleared_chat_streams_without_activation() {
    let (provider, rig) = rig();
    let request = request("agy");
    let started = rig.hosts.prepare(&request).await.unwrap();

    assert!(stream_prepared(&rig, &request, &started).await.is_ok());
    assert!(provider.activated_external_ids.lock().unwrap().is_empty());
    assert_eq!(provider.calls_to("stream first"), 1);
}

async fn stream_prepared(
    rig: &Rig,
    request: &TurnRequest,
    started: &TurnSession,
) -> Result<TurnCompletion, TurnStreamError> {
    let hooks = TurnHooks::new(
        rig.runtime.shared_state(),
        rig.hosts.clone(),
        None,
        request.target.clone(),
        "agy".into(),
        Default::default(),
        TurnNotifications::new(
            Some(rig.output.clone()),
            request,
            started.message_id.clone(),
            Arc::new(()),
        ),
    );
    let mut output = TurnOutput::new(Some(rig.output.as_ref()), request, started, &hooks);
    rig.fake.finish.notify_one();
    tokio::time::timeout(WAIT, rig.hosts.stream(request, &mut output))
        .await
        .expect("the synthetic stream returns")
}

fn change_project(rig: &Rig) {
    let mut moved = target();
    moved.project_id = "33333333-0000-4000-8000-000000000002".into();
    *rig.fake.row.lock().unwrap() = Some(moved);
}

#[tokio::test]
async fn changed_identity_before_stream_stops_the_old_provider_before_any_turn_effect() {
    let mut project = target();
    project.project_id = "33333333-0000-4000-8000-000000000002".into();
    let mut session_id = target();
    session_id.session_id = "33333333-0000-4000-8000-000000000003".into();
    let mut conversation = target();
    conversation.conversation_id = "different-chat".into();
    for changed in [project, session_id, conversation] {
        let (provider, rig) = rig();
        let request = request("agy");
        rig.fake.ended.store(true, Ordering::SeqCst);
        let started = rig.hosts.prepare(&request).await.unwrap();
        let session = rig.hosts.session(&request.target).unwrap();
        *rig.fake.row.lock().unwrap() = Some(changed);
        let before = rig.fake.calls().len();

        let refused = stream_prepared(&rig, &request, &started).await;

        assert!(matches!(refused, Err(TurnStreamError::Internal)));
        assert_eq!(&rig.fake.calls()[before..], &["read", "stop"]);
        assert!(session.state().active_token().is_none());
        assert!(rig.hosts.session(&request.target).is_none());
        assert_eq!(provider.launch_count(), 1);
    }
}

#[tokio::test]
async fn changed_identity_before_prepare_stops_the_old_provider_without_launching() {
    let (provider, rig) = rig();
    let request = request("agy");
    let session = prepare(&rig, "agy").await;
    change_project(&rig);
    let before = rig.fake.calls().len();

    let refused = rig.hosts.prepare(&request).await.err();

    assert_eq!(refused.as_deref(), Some(UNAVAILABLE));
    assert_eq!(&rig.fake.calls()[before..], &["read", "stop"]);
    assert!(session.state().active_token().is_none());
    assert!(rig.hosts.session(&request.target).is_none());
    assert_eq!(provider.launch_count(), 1);
}

#[tokio::test]
async fn missing_row_before_stream_stops_the_previous_provider() {
    let (provider, rig) = rig();
    let request = request("agy");
    rig.fake.ended.store(true, Ordering::SeqCst);
    let started = rig.hosts.prepare(&request).await.unwrap();
    let session = rig.hosts.session(&request.target).unwrap();
    rig.fake.missing.store(true, Ordering::SeqCst);
    let before = rig.fake.calls().len();

    let refused = stream_prepared(&rig, &request, &started).await;

    assert!(matches!(refused, Err(TurnStreamError::Internal)));
    assert_eq!(&rig.fake.calls()[before..], &["read", "stop"]);
    assert!(session.state().active_token().is_none());
    assert!(rig.hosts.session(&request.target).is_none());
    assert_eq!(provider.launch_count(), 1);
}

#[tokio::test]
async fn unchanged_row_can_activate_and_stream_without_relaunching() {
    let (provider, rig) = rig();
    let request = request("agy");
    rig.fake.ended.store(true, Ordering::SeqCst);
    let started = rig.hosts.prepare(&request).await.unwrap();
    let before = rig.fake.calls().len();

    let streamed = stream_prepared(&rig, &request, &started).await;

    assert!(streamed.is_ok());
    assert!(rig.fake.calls()[before..].ends_with(&["activate".into(), "stream first".into()]));
    assert_eq!(provider.launch_count(), 1);
    assert_eq!(provider.calls_to("stop"), 0);
}

#[tokio::test]
async fn failed_row_read_refuses_stream_and_prepare_without_stopping_the_provider() {
    let (provider, rig) = rig();
    let request = request("agy");
    rig.fake.ended.store(true, Ordering::SeqCst);
    let started = rig.hosts.prepare(&request).await.unwrap();
    let session = rig.hosts.session(&request.target).unwrap();
    rig.fake.read_failed.store(true, Ordering::SeqCst);
    let before = rig.fake.calls().len();

    let refused = stream_prepared(&rig, &request, &started).await;
    let prepare_refusal = rig.hosts.prepare(&request).await.err();

    assert!(matches!(refused, Err(TurnStreamError::Internal)));
    assert_eq!(prepare_refusal.as_deref(), Some(UNAVAILABLE));
    assert_eq!(&rig.fake.calls()[before..], &["read", "read"]);
    assert!(session.state().active_token().is_none());
    assert!(session.state().host_ready());
    assert_eq!(provider.launch_count(), 1);
}

#[tokio::test]
async fn unconfirmed_stop_after_identity_change_is_retried_before_prepare() {
    let (provider, rig) = rig();
    let request = request("agy");
    rig.fake.ended.store(true, Ordering::SeqCst);
    let started = rig.hosts.prepare(&request).await.unwrap();
    let session = rig.hosts.session(&request.target).unwrap();
    change_project(&rig);
    rig.fake.stop_failed.store(true, Ordering::SeqCst);
    let before = rig.fake.calls().len();

    let refused = stream_prepared(&rig, &request, &started).await;
    assert!(matches!(refused, Err(TurnStreamError::Internal)));
    assert_eq!(&rig.fake.calls()[before..], &["read", "stop"]);
    assert!(session.state().must_stop);
    assert!(session.state().active_token().is_none());

    rig.fake.stop_failed.store(false, Ordering::SeqCst);
    let before_retry = rig.fake.calls().len();
    assert_eq!(
        rig.hosts.prepare(&request).await.err().as_deref(),
        Some(UNAVAILABLE)
    );
    assert_eq!(&rig.fake.calls()[before_retry..], &["stop", "read"]);
    assert_eq!(provider.launch_count(), 1);
}

#[tokio::test]
async fn changed_workspace_before_stream_is_used_by_the_next_launch_and_tool_policy() {
    let (provider, rig) = rig();
    let request = request("agy");
    let old_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .canonicalize()
        .unwrap();
    let new_root = old_root.join("tests").canonicalize().unwrap();
    *rig.fake.root.lock().unwrap() = Some(old_root.clone());
    rig.fake.ended.store(true, Ordering::SeqCst);
    let started = rig.hosts.prepare(&request).await.unwrap();
    let session = rig.hosts.session(&request.target).unwrap();
    *rig.fake.root.lock().unwrap() = Some(new_root.clone());
    let before = rig.fake.calls().len();

    let refused = stream_prepared(&rig, &request, &started).await;

    assert!(matches!(refused, Err(TurnStreamError::Internal)));
    assert_eq!(&rig.fake.calls()[before..], &["read", "stop"]);
    assert!(session.state().active_token().is_none());
    assert!(rig.hosts.session(&request.target).is_none());
    assert_ne!(
        rig.hosts.tool_policy(&request.target).project_root,
        Some(old_root)
    );

    let start_after_move = rig.hosts.prepare(&request).await.unwrap();
    assert_eq!(provider.launch_count(), 2);
    assert_eq!(provider.calls_to("stop"), 1);
    assert_eq!(
        provider.launches.lock().unwrap()[1].row_root.as_ref(),
        Some(&new_root)
    );
    assert_eq!(
        rig.hosts.tool_policy(&request.target).project_root,
        Some(new_root)
    );
    assert!(
        stream_prepared(&rig, &request, &start_after_move)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn prepare_relaunches_when_workspace_moves_or_disappears_between_turns() {
    let old_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .canonicalize()
        .unwrap();
    for new_root in [Some(old_root.join("tests").canonicalize().unwrap()), None] {
        let (provider, rig) = rig();
        let request = request("agy");
        *rig.fake.root.lock().unwrap() = Some(old_root.clone());
        let first = rig.hosts.prepare(&request).await.unwrap();
        assert!(stream_prepared(&rig, &request, &first).await.is_ok());
        *rig.fake.root.lock().unwrap() = new_root.clone();

        let next = rig.hosts.prepare(&request).await.unwrap();

        assert_eq!(provider.calls_to("stop"), 1);
        assert_eq!(provider.launch_count(), 2);
        assert_eq!(provider.launches.lock().unwrap()[1].row_root, new_root);
        assert_eq!(
            rig.hosts.tool_policy(&request.target).project_root,
            new_root
        );
        assert!(stream_prepared(&rig, &request, &next).await.is_ok());
    }
}

async fn prepare_with_feedback(rig: &Rig) -> Arc<Session> {
    let session = prepare(rig, "agy").await;
    {
        let mut state = session.state();
        state.approved.push("live-only".into());
        state.plan.feedback = Some("pending fixture feedback".into());
    }
    session
}

fn assert_retained_feedback(session: &Session) {
    let state = session.state();
    assert!(state.approved.iter().any(|key| key == "live-only"));
    assert_eq!(
        state.plan.feedback.as_deref(),
        Some("pending fixture feedback")
    );
}

async fn assert_refused(rig: &Rig) {
    assert_eq!(
        rig.hosts
            .prepare(&request("agy"))
            .await
            .err()
            .expect("prepare must refuse before a provider can stream"),
        UNAVAILABLE
    );
}

async fn begin_stream(rig: &Rig, id: &str) {
    let frame = json!({"type":"chat_message", "conversation_id":ID, "request_id":id,
        "content":"hello", "provider":"agy"});
    rig.runtime
        .handle(&rig.connection, "chat_message", frame)
        .await
        .unwrap();
    tokio::time::timeout(WAIT, rig.fake.started.notified())
        .await
        .expect("prepared session reaches the provider stream");
}

async fn stream(rig: &Rig, id: &str) {
    begin_stream(rig, id).await;
    rig.fake.finish.notify_one();
}

fn assert_retained(rig: &Rig, previous: &Arc<Session>) {
    let current = rig
        .hosts
        .session(&target())
        .expect("same session stays registered");
    assert!(
        Arc::ptr_eq(previous, &current),
        "relaunch replaced the session"
    );
    assert!(current.state().approved.iter().any(|key| key == "stored"));
}

#[tokio::test]
async fn lost_child_gets_one_fresh_launch_and_keeps_the_session() {
    let (provider, rig) = rig();
    let original = prepare_with_feedback(&rig).await;
    provider.needed.store(true, Ordering::SeqCst);
    prepare(&rig, "agy").await;
    assert_eq!(provider.launch_count(), 2);
    assert!(
        rig.fake
            .calls()
            .ends_with(&["stop".into(), "launch".into(), "start agy".into()])
    );
    assert_retained(&rig, &original);
    assert_retained_feedback(&original);
    stream(&rig, "after-loss").await;
}

#[tokio::test]
async fn unconfirmed_stop_blocks_launch_until_stop_succeeds() {
    let (provider, rig) = rig();
    let original = prepare(&rig, "agy").await;
    provider.needed.store(true, Ordering::SeqCst);
    rig.fake.stop_failed.store(true, Ordering::SeqCst);
    assert_refused(&rig).await;
    assert_eq!(provider.launch_count(), 1);
    assert_retained(&rig, &original);
    rig.fake.stop_failed.store(false, Ordering::SeqCst);
    prepare(&rig, "agy").await;
    assert_eq!(provider.launch_count(), 2);
    assert_retained(&rig, &original);
    stream(&rig, "after-confirmed-stop").await;
}

#[tokio::test]
async fn launch_failure_has_no_start_and_a_good_retry_still_streams() {
    let (provider, rig) = rig();
    let original = prepare_with_feedback(&rig).await;
    provider.needed.store(true, Ordering::SeqCst);
    provider.fail_launch.store(true, Ordering::SeqCst);
    assert_refused(&rig).await;
    assert_eq!(provider.calls_to("start agy"), 1);
    assert_eq!(provider.launch_count(), 2);
    assert_retained(&rig, &original);
    assert_eq!(
        rig.hosts
            .switch_model(&target(), "unavailable")
            .await
            .unwrap_err(),
        UNAVAILABLE
    );
    assert_eq!(provider.calls_to("switch unavailable"), 0);
    provider.fail_launch.store(false, Ordering::SeqCst);
    prepare(&rig, "agy").await;
    assert_eq!(provider.launch_count(), 3);
    assert_eq!(provider.calls_to("stop"), 1);
    assert_retained(&rig, &original);
    assert_retained_feedback(&original);
    stream(&rig, "after-good-retry").await;
}

async fn retry_after_start_failure(mismatch: bool) -> usize {
    let (provider, rig) = rig();
    let original = prepare_with_feedback(&rig).await;
    provider.needed.store(true, Ordering::SeqCst);
    provider.fail_start.store(!mismatch, Ordering::SeqCst);
    rig.fake.wrong_provider.store(mismatch, Ordering::SeqCst);
    assert_refused(&rig).await;
    assert!(
        rig.fake
            .calls()
            .ends_with(&["start agy".into(), "stop".into()])
    );
    assert_retained(&rig, &original);
    provider.fail_start.store(false, Ordering::SeqCst);
    rig.fake.wrong_provider.store(false, Ordering::SeqCst);
    prepare(&rig, "agy").await;
    assert_retained(&rig, &original);
    assert_retained_feedback(&original);
    stream(&rig, "after-cleanup").await;
    provider.launch_count()
}

#[tokio::test]
async fn failed_start_is_cleaned_up_before_a_fresh_retry() {
    assert_eq!(retry_after_start_failure(false).await, 3);
}

#[tokio::test]
async fn mismatched_start_is_cleaned_up_before_a_fresh_retry() {
    assert_eq!(retry_after_start_failure(true).await, 3);
}

#[tokio::test]
async fn unconfirmed_cleanup_prevents_another_launch() {
    let (provider, rig) = rig();
    let original = prepare(&rig, "agy").await;
    provider.needed.store(true, Ordering::SeqCst);
    provider.fail_start.store(true, Ordering::SeqCst);
    provider.fail_cleanup.store(true, Ordering::SeqCst);
    for _ in 0..2 {
        assert_refused(&rig).await;
        assert_eq!(provider.launch_count(), 2);
        assert_retained(&rig, &original);
    }
    provider.fail_start.store(false, Ordering::SeqCst);
    rig.fake.stop_failed.store(false, Ordering::SeqCst);
    prepare(&rig, "agy").await;
    assert_eq!(provider.launch_count(), 3);
    assert_retained(&rig, &original);
    stream(&rig, "after-cleanup-confirmed").await;
}

#[tokio::test]
async fn switch_model_relaunch_uses_the_new_live_model() {
    let (provider, rig) = rig();
    let original = prepare(&rig, "agy").await;
    rig.hosts
        .switch_model(&target(), "new-model")
        .await
        .unwrap();
    prepare(&rig, "agy").await;
    let launches = provider.launches.lock().unwrap();
    assert_eq!(launches.len(), 2);
    assert_eq!(launches[1].row_model.as_deref(), Some("new-model"));
    assert_eq!(launches[1].request_model.as_deref(), Some("new-model"));
    assert_retained(&rig, &original);
}

#[tokio::test]
async fn fresh_launch_uses_the_stricter_row_mode() {
    let (provider, rig) = rig();
    prepare(&rig, "agy").await;
    provider.needed.store(true, Ordering::SeqCst);
    rig.fake.plan_mode.store(true, Ordering::SeqCst);
    let mut request = request("agy");
    request.live_config = Some(LiveConfig {
        mode: ChatMode::Bypass,
        ..LiveConfig::default()
    });
    rig.hosts.prepare(&request).await.unwrap();
    let launches = provider.launches.lock().unwrap();
    assert_eq!(launches.len(), 2);
    assert_eq!(launches[0].row_mode, ChatMode::Bypass);
    assert_eq!(launches[1].row_mode, ChatMode::Plan);
    assert_eq!(launches[1].request_mode, Some(ChatMode::Plan));
}

#[tokio::test]
async fn fresh_launch_uses_the_stricter_live_mode() {
    let (provider, rig) = rig();
    prepare(&rig, "agy").await;
    provider.needed.store(true, Ordering::SeqCst);
    let mut request = request("agy");
    request.live_config = Some(LiveConfig {
        mode: ChatMode::Plan,
        ..LiveConfig::default()
    });
    rig.hosts.prepare(&request).await.unwrap();
    let launches = provider.launches.lock().unwrap();
    assert_eq!(launches.len(), 2);
    assert_eq!(launches[0].row_mode, ChatMode::Bypass);
    assert_eq!(launches[1].row_mode, ChatMode::Plan);
    assert_eq!(launches[1].request_mode, Some(ChatMode::Plan));
}

#[tokio::test]
async fn mode_change_on_relaunch_resets_plan_approval_and_feedback() {
    let (provider, rig) = rig();
    let session = prepare_with_feedback(&rig).await;
    session.state().plan.approved = true;
    provider.needed.store(true, Ordering::SeqCst);
    rig.fake.plan_mode.store(true, Ordering::SeqCst);
    let mut request = request("agy");
    request.live_config = Some(LiveConfig {
        mode: ChatMode::Plan,
        ..LiveConfig::default()
    });

    rig.hosts.prepare(&request).await.unwrap();

    assert_retained(&rig, &session);
    let state = session.state();
    assert!(
        !state.plan.approved,
        "the old plan approval must be cleared"
    );
    assert!(state.plan.feedback.is_none());
    assert!(state.approved.iter().any(|key| key == "live-only"));
}

#[tokio::test]
async fn mode_change_on_relaunch_resets_plan_only_after_retry_succeeds() {
    let (provider, rig) = rig();
    let session = prepare_with_feedback(&rig).await;
    session.state().plan.approved = true;
    provider.needed.store(true, Ordering::SeqCst);
    provider.fail_start.store(true, Ordering::SeqCst);
    rig.fake.plan_mode.store(true, Ordering::SeqCst);
    let mut request = request("agy");
    request.live_config = Some(LiveConfig {
        mode: ChatMode::Plan,
        ..LiveConfig::default()
    });

    assert!(rig.hosts.prepare(&request).await.is_err());
    assert!(session.state().plan.approved);
    assert_retained_feedback(&session);

    provider.fail_start.store(false, Ordering::SeqCst);
    rig.hosts.prepare(&request).await.unwrap();

    assert_retained(&rig, &session);
    let state = session.state();
    assert!(!state.plan.approved, "the retry must still clear approval");
    assert!(state.plan.feedback.is_none());
    assert!(state.approved.iter().any(|key| key == "live-only"));
}

#[tokio::test]
async fn stricter_stored_mode_on_relaunch_clears_old_plan_approval() {
    let (provider, rig) = rig();
    let session = prepare(&rig, "agy").await;
    session.state().plan.approve(ChatMode::Bypass);
    provider.needed.store(true, Ordering::SeqCst);
    rig.fake.plan_mode.store(true, Ordering::SeqCst);
    let mut request = request("agy");
    request.live_config = Some(LiveConfig {
        mode: ChatMode::Bypass,
        ..LiveConfig::default()
    });

    let started = rig.hosts.prepare(&request).await.unwrap();

    assert_eq!(started.config.mode, ChatMode::Plan);
    assert_retained(&rig, &session);
    assert!(
        !session.state().plan.approved,
        "the stricter stored mode must clear the old approval"
    );
}

#[tokio::test]
async fn unchanged_effective_mode_on_relaunch_preserves_plan_state() {
    let (provider, rig) = rig();
    rig.fake.plan_mode.store(true, Ordering::SeqCst);
    let session = prepare(&rig, "agy").await;
    session.state().plan.approve(ChatMode::Plan);
    let mut request = request("agy");
    request.live_config = Some(LiveConfig {
        mode: ChatMode::Bypass,
        ..LiveConfig::default()
    });

    provider.needed.store(true, Ordering::SeqCst);
    let started = rig.hosts.prepare(&request).await.unwrap();
    assert_eq!(started.config.mode, ChatMode::Plan);
    assert!(
        session.state().plan.approved,
        "the unchanged effective mode must preserve approval"
    );

    session
        .state()
        .plan
        .request_changes(Some("revise the plan"));
    provider.needed.store(true, Ordering::SeqCst);
    let started = rig.hosts.prepare(&request).await.unwrap();
    assert_eq!(started.config.mode, ChatMode::Plan);
    assert_retained(&rig, &session);
    assert_eq!(
        session.state().plan.feedback.as_deref(),
        Some("revise the plan")
    );
}

#[tokio::test]
async fn relaunch_restores_the_users_mode_after_a_provider_restriction() {
    let (provider, rig) = rig();
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .canonicalize()
        .unwrap();
    *rig.fake.root.lock().unwrap() = Some(root.clone());
    rig.fake.normal_mode.store(true, Ordering::SeqCst);
    let first = "provider-mode-tighten-before-restore";
    stream(&rig, first).await;
    let mut initial_frames = Vec::new();
    rig.receive_frames(&mut initial_frames, |frame| {
        frame["request_id"] == first && frame["done"] == true
    })
    .await
    .expect("the original turn finishes");
    assert!(
        initial_frames.iter().any(|frame| {
            frame["provider_current_mode_id"] == "plan" && frame["mode"] == "plan"
        })
    );
    let session = rig.hosts.session(&target()).unwrap();

    provider.needed.store(true, Ordering::SeqCst);
    let second = "restarted-under-user-mode";
    begin_stream(&rig, second).await;
    let hooks = rig
        .hosts
        .callbacks(&target())
        .unwrap()
        .hooks(second)
        .unwrap();
    assert_retained(&rig, &session);
    {
        let launches = provider.launches.lock().unwrap();
        assert_eq!(launches.len(), 2);
        assert_eq!(launches[1].row_mode, ChatMode::Normal);
    }
    assert_eq!(hooks.event_mode(), Some(ChatMode::Normal));
    let answer = hooks
        .before_tool(ToolCall {
            name: "Write".into(),
            input: json!({"file_path": root.join("result.txt"), "content": "fixture"}),
            tool_use_id: Some("write-after-relaunch".into()),
        })
        .await;
    assert!(matches!(answer.gate, ToolGate::Ask(_)), "{:?}", answer.gate);
    assert!(rig.frames().iter().any(|frame| {
        frame["type"] == "mode_changed"
            && frame["reason"] == "session_restored"
            && frame["mode"] == "normal"
    }));
    rig.fake.finish.notify_one();
}

#[tokio::test]
async fn default_provider_reuses_the_prepared_host() {
    let (provider, rig) = rig();
    let original = prepare(&rig, "claude").await;
    prepare(&rig, "claude").await;
    assert_eq!(provider.launch_count(), 1);
    assert_retained(&rig, &original);
}

#[tokio::test]
async fn slow_relaunch_does_not_block_a_different_chat() {
    let (provider, rig) = rig();
    prepare(&rig, "agy").await;
    provider.needed.store(true, Ordering::SeqCst);
    rig.fake.hold_stop.store(true, Ordering::SeqCst);
    let hosts = rig.hosts.clone();
    let mut relaunch = tokio::spawn(async move { hosts.prepare(&request("agy")).await });
    let stop_began = tokio::time::timeout(WAIT, async {
        tokio::select! {
            _ = rig.fake.stopped.notified() => true,
            result = &mut relaunch => {
                result.expect("prepare task completed").expect("prepare without relaunch");
                false
            }
        }
    })
    .await
    .expect("prepare neither stopped nor returned");
    assert!(stop_began, "prepare reused the host without stopping it");

    let mut other = request("claude");
    other.target.conversation_id = "different-chat".into();
    tokio::time::timeout(WAIT, rig.hosts.prepare(&other))
        .await
        .expect("different chat has its own gate")
        .expect("different chat prepares while AGY is stopping");
    rig.fake.resume_stop.notify_one();
    relaunch.await.unwrap().unwrap();
    assert_eq!(provider.launch_count(), 3);
}

#[tokio::test]
async fn concurrent_prepares_share_one_relaunch() {
    let (provider, rig) = rig();
    let original = prepare(&rig, "agy").await;
    provider.needed.store(true, Ordering::SeqCst);
    let request = request("agy");
    let (first, second) = tokio::join!(rig.hosts.prepare(&request), rig.hosts.prepare(&request));
    first.unwrap();
    second.unwrap();
    assert_eq!(provider.launch_count(), 2);
    assert_retained(&rig, &original);
}

#[tokio::test]
async fn active_turn_refuses_relaunch_without_stopping_its_host() {
    let (provider, rig) = rig();
    begin_stream(&rig, "keep-current").await;
    provider.needed.store(true, Ordering::SeqCst);
    assert_refused(&rig).await;
    assert_eq!(provider.launch_count(), 1);
    assert!(!rig.fake.calls().iter().any(|call| call == "stop"));
    rig.fake.finish.notify_one();
    rig.receive_frames(&mut Vec::new(), |frame| {
        frame["request_id"] == "keep-current" && frame["sdk_session_id"] == "fixture-sdk"
    })
    .await
    .expect("the running turn still completes normally");
    prepare(&rig, "agy").await;
    assert_eq!(provider.launch_count(), 2);
}

async fn relaunch_after_interrupt(interrupt_fails: bool) -> (bool, bool) {
    let (provider, rig) = rig();
    begin_stream(&rig, "old-turn").await;
    let original = rig.hosts.session(&target()).unwrap();
    let old = rig.hosts.callbacks(&target()).unwrap();
    rig.fake
        .interrupt_failed
        .store(interrupt_fails, Ordering::SeqCst);
    let end = async {
        interactions::wait_for_prompt(&rig).await.unwrap();
        rig.hosts.end(&target(), TurnEnd::Stop).await.unwrap();
    };
    let (approval, ()) = tokio::join!(old.approval("old-turn", "pending", "Write"), end);
    assert!(approval.is_err());
    assert!(rig.pending().await.is_none());
    rig.fake.finish.notify_one();
    prepare(&rig, "agy").await;
    assert_eq!(provider.launch_count(), 2);
    assert_retained(&rig, &original);
    begin_stream(&rig, "new-turn").await;
    let stale_callbacks_refused = (
        old.hooks("old-turn").is_err(),
        old.hooks("new-turn").is_err(),
    );
    rig.fake.finish.notify_one();
    stale_callbacks_refused
}

#[tokio::test]
async fn interrupted_turn_relaunches_and_drops_stale_callbacks() {
    assert_eq!(relaunch_after_interrupt(false).await, (true, true));
}

#[tokio::test]
async fn failed_interrupt_relaunches_and_drops_stale_callbacks() {
    assert_eq!(relaunch_after_interrupt(true).await, (true, true));
}

#[tokio::test]
async fn dropped_relaunch_cleans_up_and_keeps_the_same_session() {
    let (provider, rig) = rig();
    let original = prepare(&rig, "agy").await;
    provider.needed.store(true, Ordering::SeqCst);
    rig.fake.hold_start.store(true, Ordering::SeqCst);
    let hosts = rig.hosts.clone();
    let mut preparing = tokio::spawn(async move { hosts.prepare(&request("agy")).await });
    let start_began = tokio::time::timeout(WAIT, async {
        tokio::select! {
            _ = rig.fake.starting.notified() => true,
            result = &mut preparing => {
                result.expect("prepare task completed").expect("prepare without relaunch");
                false
            }
        }
    })
    .await
    .expect("prepare neither started nor returned");
    assert!(start_began, "prepare reused the host without a new Start");
    preparing.abort();
    assert!(
        preparing
            .await
            .err()
            .expect("prepare task cancelled")
            .is_cancelled()
    );
    rig.fake.hold_start.store(false, Ordering::SeqCst);
    prepare(&rig, "agy").await;
    assert_eq!(provider.launch_count(), 3);
    assert_eq!(provider.calls_to("stop"), 2);
    assert_retained(&rig, &original);
    stream(&rig, "after-dropped-start").await;
}
