use super::relaunch::wait_for_marker;
use super::*;
use crate::turn_hooks::TurnHooks;
use crate::turn_output::{TurnNotifications, TurnStreamError};
use crate::ws_turn::{TurnCompletion, TurnOutput};

fn direct_hooks(
    hosts: Arc<dyn TurnHost>,
    request: &TurnRequest,
    sender: Arc<dyn WsSender>,
) -> TurnHooks {
    TurnHooks::new(
        Arc::default(),
        hosts,
        None,
        request.target.clone(),
        "agy".into(),
        ContextQueue::default(),
        TurnNotifications::new(
            Some(sender),
            request,
            "fixture-message".into(),
            Arc::new(()),
        ),
    )
}

async fn stream_directly(
    hosts: &Arc<dyn TurnHost>,
    request: &TurnRequest,
    sender: Arc<dyn WsSender>,
) -> Result<Result<TurnCompletion, TurnStreamError>> {
    let session = hosts.prepare(request).await.map_err(anyhow::Error::msg)?;
    let hooks = direct_hooks(hosts.clone(), request, sender.clone());
    let mut output = TurnOutput::new(Some(sender.as_ref()), request, &session, &hooks);
    tokio::time::timeout(Duration::from_secs(5), hosts.stream(request, &mut output))
        .await
        .context("the stream did not finish")
}

#[tokio::test]
async fn agy_reports_a_real_error_with_an_unchanged_turn_count() -> Result<()> {
    let fixture = Fixture::new(concat!(
        "launch 1\n",
        "expect-stdin-json {\"event\":\"user\",\"message\":{\"content\":\"/fixture message\"}}\n",
        "stdout {\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"conversation_id\":\"provider-id\",\"num_turns\":1}}\n",
        "expect-stdin-json {\"event\":\"user\",\"message\":{\"content\":\"Second question\"}}\n",
        "write second-prompt-seen yes\n",
        "stdout {\"event\":\"result\",\"result\":{\"status\":\"ERROR\",\"conversation_id\":\"provider-id\",\"num_turns\":1,\"error\":\"provider-diagnostic-sentinel\"}}\n",
        "sleep 60000\nexit 0\n",
    ))?;
    let mut request = request();
    let mut launch = fixture.launch();
    launch.agy_hook_proof = Some(fixture.proof(&request.target)?);
    let hosts = fixture.hosts(&request.target, launch);
    let output = Arc::new(Frames::default());

    let first = stream_directly(&hosts, &request, output.clone())
        .await?
        .expect("first turn must complete before the equal-count error");
    assert_eq!(first.sdk_session_id, "provider-id");
    request.request_id = "second".into();
    request.content = "Second question".into();
    let result = stream_directly(&hosts, &request, output.clone()).await?;

    assert_eq!(fs::read(fixture.cwd.join("second-prompt-seen"))?, b"yes");
    assert!(matches!(result, Err(TurnStreamError::Internal)));
    assert!(output.values.lock().unwrap().is_empty());
    assert!(Record::read(&fixture.records, 2).is_none());
    Ok(())
}

#[tokio::test]
async fn agy_unsolicited_canceled_result_completes_once() -> Result<()> {
    let fixture = Fixture::new(concat!(
        "launch 1\n",
        "expect-stdin-json {\"event\":\"user\",\"message\":{\"content\":\"/fixture message\"}}\n",
        "stdout {\"event\":\"result\",\"result\":{\"status\":\"CANCELED\",\"conversation_id\":\"provider-id\"}}\n",
        "sleep 60000\nexit 0\n",
    ))?;
    let request = request();
    let mut launch = fixture.launch();
    launch.agy_hook_proof = Some(fixture.proof(&request.target)?);
    let hosts = fixture.hosts(&request.target, launch);
    let runtime = ChatRuntime::default().with_turn_host(hosts.clone());
    let output = Arc::new(Frames::default());

    run_turn(&runtime, &hosts, request.clone(), output.clone()).await?;

    {
        let output = output.values.lock().unwrap();
        let terminal = output
            .iter()
            .filter(|frame| frame["done"] == true || frame["type"] == "error")
            .collect::<Vec<_>>();
        assert_eq!(terminal.len(), 1);
        assert_eq!(terminal[0]["sdk_session_id"], "provider-id");
    }
    hosts
        .end(&request.target, TurnEnd::Stop)
        .await
        .map_err(anyhow::Error::msg)?;
    Ok(())
}

#[tokio::test]
async fn agy_explicit_stop_discards_a_late_canceled_result() -> Result<()> {
    let fixture = Fixture::new("launch *\nexit 125\n")?;
    fs::write(
        &fixture.executable,
        concat!(
            "#!/bin/sh\n",
            "canceled='{\"event\":\"result\",\"result\":{\"status\":\"CANCELED\",\"conversation_id\":\"provider-id\"}}'\n",
            "trap 'printf \"%s\\n\" \"$canceled\"; exit 0' TERM\n",
            "IFS= read -r prompt || exit 125\n",
            "printf '%s' \"$$\" > child-pid\n",
            "printf '%s\\n' '{\"event\":\"step_update\",\"step_update\":{\"conversation_id\":\"provider-id\",\"step_index\":1,\"state\":\"ACTIVE\",\"step_type\":\"agent_response\",\"text_delta\":\"before stop\"}}'\n",
            "while :; do /bin/sleep 1; done\n",
        ),
    )?;
    let request = request();
    let mut launch = fixture.launch();
    launch.agy_hook_proof = Some(fixture.proof(&request.target)?);
    let hosts = fixture.hosts(&request.target, launch);
    let session = hosts.prepare(&request).await.map_err(anyhow::Error::msg)?;
    let sender = Arc::new(Frames::default());
    let hooks = direct_hooks(hosts.clone(), &request, sender.clone());
    let mut output = TurnOutput::new(Some(sender.as_ref()), &request, &session, &hooks);
    let mut stream = hosts.stream(&request, &mut output);
    let frames = sender.clone();
    drive_until(&mut stream, move || saw_delta(&frames, "before stop")).await?;

    let (result, ended) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(stream, hosts.end(&request.target, TurnEnd::Stop))
    })
    .await
    .context("the turn did not stop while stdout was pending")?;

    ended.map_err(anyhow::Error::msg)?;
    assert!(result.is_err(), "a revoked turn must not complete");
    assert_eq!(sender.values.lock().unwrap().len(), 1);
    assert_fixture_child_reaped(&fixture).await
}

#[tokio::test]
async fn agy_refuses_a_write_if_stale_stdout_arrives_after_prepare() -> Result<()> {
    let mut fixture = Fixture::new("launch *\nexit 125\n")?;
    fs::write(
        &fixture.executable,
        concat!(
            "#!/bin/sh\n",
            "IFS= read -r prompt || exit 125\n",
            "printf '%s\\n' '{\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"conversation_id\":\"provider-id\"}}'\n",
            "while [ ! -f release-late-output ]; do /bin/sleep 0.01; done\n",
            "printf '%s' '{\"event\":\"result\",\"result\":{\"status\":\"CANCELED\"'\n",
            "printf yes > late-output-sent\n",
            "IFS= read -r prompt || exit 0\n",
            "printf yes > second-prompt-seen\n",
        ),
    )?;
    fixture.host = Arc::new(Host::for_test(
        fixture.executable.clone(),
        fixture.environment.clone(),
        None,
    ));
    let mut request = request();
    let mut launch = fixture.launch();
    launch.agy_hook_proof = Some(fixture.proof(&request.target)?);
    let hosts = fixture.hosts(&request.target, launch);
    let sender = Arc::new(Frames::default());
    let first = stream_directly(&hosts, &request, sender.clone())
        .await?
        .expect("first prompt must complete before testing stale output");
    assert_eq!(first.sdk_session_id, "provider-id");
    request.request_id = "second".into();
    request.content = "Do not write this prompt".into();
    let session = hosts.prepare(&request).await.map_err(anyhow::Error::msg)?;
    fs::write(fixture.cwd.join("release-late-output"), b"yes")?;
    let marker = fixture.cwd.join("late-output-sent");
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut checks = tokio::time::interval(Duration::from_millis(10));
        loop {
            checks.tick().await;
            if fs::read(&marker).as_deref().ok() == Some(b"yes") {
                // Let the runtime collect pipe readiness before the pre-write poll.
                checks.reset();
                checks.tick().await;
                break;
            }
        }
    })
    .await
    .context("fixture never sent the partial stale result")?;
    let hooks = direct_hooks(hosts.clone(), &request, sender.clone());
    let mut output = TurnOutput::new(Some(sender.as_ref()), &request, &session, &hooks);

    let result = tokio::time::timeout(Duration::from_secs(5), hosts.stream(&request, &mut output))
        .await
        .context("the pre-write check did not finish")?;

    assert!(result.is_err(), "partial stale output must reject the turn");
    assert!(!fixture.cwd.join("second-prompt-seen").exists());
    assert!(sender.values.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn agy_process_refuses_stale_stdout_before_writing_a_prompt() -> Result<()> {
    let fixture = Fixture::new(concat!(
        "launch *\n",
        "expect-stdin-json {\"event\":\"user\",\"message\":{\"content\":\"/fixture message\"}}\n",
        "stdout {\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"conversation_id\":\"provider-id\"}}\n",
        "stdout {\"event\":\"result\",\"result\":{\"status\":\"CANCELED\",\"conversation_id\":\"provider-id\"}}\n",
        "write stale-ready yes\n",
        "read-stdin\nexit 0\n",
    ))?;
    let request = request();
    let mut launch = fixture.launch();
    launch.agy_hook_proof = Some(fixture.proof(&request.target)?);
    let hosts = fixture.hosts(&request.target, launch);
    let first = stream_directly(&hosts, &request, Arc::new(Frames::default()))
        .await?
        .expect("the first prompt must complete");
    assert_eq!(first.sdk_session_id, "provider-id");
    wait_for_marker(&fixture.cwd.join("stale-ready")).await?;

    // Reach the write guard independently of the registry's readiness check.
    let slot = fixture
        .host
        .slot(&request.target)
        .context("AGY child slot")?;
    let (mut active, _) = slot.begin().await.context("active AGY child")?;
    let result = active
        .process()
        .write_prompt(b"{\"event\":\"user\",\"message\":{\"content\":\"second prompt\"}}\n")
        .await;
    assert!(
        matches!(result, Err(TurnStreamError::Connection)),
        "stale stdout must reject the prompt before writing, got {result:?}"
    );
    active.keep();
    fixture
        .host
        .stop(&request.target)
        .await
        .map_err(anyhow::Error::msg)?;
    assert_eq!(
        fixture.record().await?.stdin.as_deref(),
        Some(b"".as_slice())
    );
    Ok(())
}

#[tokio::test]
async fn agy_skips_invalid_utf8_and_reads_the_next_result() -> Result<()> {
    let fixture = Fixture::new("launch *\nexit 125\n")?;
    fs::write(
        &fixture.executable,
        concat!(
            "#!/bin/sh\n",
            "IFS= read -r prompt || exit 125\n",
            "printf '\\377\\n'\n",
            "printf '%s\\n' '{\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"conversation_id\":\"provider-id\"}}'\n",
        ),
    )?;
    let request = request();
    let mut launch = fixture.launch();
    launch.agy_hook_proof = Some(fixture.proof(&request.target)?);
    let hosts = fixture.hosts(&request.target, launch);
    let sender = Arc::new(Frames::default());

    let result = stream_directly(&hosts, &request, sender.clone())
        .await?
        .expect("invalid UTF-8 must not discard the following valid line");

    assert_eq!(result.sdk_session_id, "provider-id");
    assert!(sender.values.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn agy_bounds_an_unterminated_stdout_record_and_reaps_the_child() -> Result<()> {
    let fixture = Fixture::new("launch *\nexit 125\n")?;
    fs::write(
        &fixture.executable,
        concat!(
            "#!/bin/sh\n",
            "IFS= read -r prompt || exit 125\n",
            "printf '%s' \"$$\" > child-pid\n",
            "/usr/bin/head -c 16777217 /dev/zero\n",
            "exec /bin/sleep 60\n",
        ),
    )?;
    let request = request();
    let mut launch = fixture.launch();
    launch.agy_hook_proof = Some(fixture.proof(&request.target)?);
    let hosts = fixture.hosts(&request.target, launch);
    let sender = Arc::new(Frames::default());

    let result = stream_directly(&hosts, &request, sender.clone()).await?;

    assert!(matches!(result, Err(TurnStreamError::Connection)));
    assert!(sender.values.lock().unwrap().is_empty());
    assert_fixture_child_reaped(&fixture).await
}

#[tokio::test]
async fn agy_only_accepted_progress_renews_deadline() -> Result<()> {
    let mut fixture = Fixture::new("launch *\nexit 125\n")?;
    fixture
        .environment
        .insert("GOBBY_AGY_ACP_PROMPT_TIMEOUT_SECONDS".into(), "10".into());
    fs::write(
        &fixture.executable,
        concat!(
            "#!/bin/sh\n",
            "IFS= read -r prompt || exit 125\n",
            "printf '%s' \"$$\" > child-pid\n",
            "init='{\"event\":\"init\",\"conversation_id\":\"provider-id\",\"init\":{\"model\":\"fixture-model\"}}'\n",
            "printf '%s\\n' \"$init\"\n",
            "printf '%s\\n' '{\"event\":\"step_update\",\"step_update\":{\"conversation_id\":\"provider-id\",\"step_index\":1,\"state\":\"ACTIVE\",\"step_type\":\"agent_response\",\"text_delta\":\"initial progress\"}}'\n",
            "while [ ! -f release-delta ]; do /bin/sleep 0.01; done\n",
            "printf '%s\\n' '{\"event\":\"step_update\",\"step_update\":{\"conversation_id\":\"provider-id\",\"step_index\":2,\"state\":\"ACTIVE\",\"step_type\":\"agent_response\",\"text_delta\":\"accepted progress\"}}'\n",
            "while [ ! -f release-noise ]; do /bin/sleep 0.01; done\n",
            "printf '\\377\\n\\n%s\\n' \"$init\"\n",
            "i=0\n",
            "while [ \"$i\" -lt 4096 ]; do\n",
            "  printf '%s\\n' '{\"event\":\"bookkeeping-not-a-chat-event\",\"ignored\":true}'\n",
            "  i=$((i+1))\n",
            "done\n",
            "printf yes > noise-sent\n",
            "exec /bin/sleep 60\n",
        ),
    )?;
    fixture.host = Arc::new(Host::for_test(
        fixture.executable.clone(),
        fixture.environment.clone(),
        None,
    ));
    let request = request();
    let mut launch = fixture.launch();
    launch.agy_hook_proof = Some(fixture.proof(&request.target)?);
    let hosts = fixture.hosts(&request.target, launch);
    let session = hosts.prepare(&request).await.map_err(anyhow::Error::msg)?;
    let sender = Arc::new(Frames::default());
    let hooks = direct_hooks(hosts.clone(), &request, sender.clone());
    let mut output = TurnOutput::new(Some(sender.as_ref()), &request, &session, &hooks);

    tokio::time::pause();
    let mut stream = hosts.stream(&request, &mut output);
    let frames = sender.clone();
    drive_until(&mut stream, move || saw_delta(&frames, "initial progress")).await?;
    tokio::time::advance(Duration::from_secs(6)).await;
    fs::write(fixture.cwd.join("release-delta"), b"yes")?;
    let frames = sender.clone();
    drive_until(&mut stream, move || saw_delta(&frames, "accepted progress")).await?;
    tokio::time::advance(Duration::from_secs(6)).await;
    fs::write(fixture.cwd.join("release-noise"), b"yes")?;
    let noise_file = fixture.cwd.join("noise-sent");
    drive_until(&mut stream, move || noise_file.exists()).await?;
    tokio::time::advance(Duration::from_secs(5)).await;
    let result = tokio::time::timeout(Duration::from_secs(1), stream).await;
    tokio::time::resume();

    assert!(matches!(result, Ok(Err(TurnStreamError::Timeout))));
    assert_fixture_child_reaped(&fixture).await
}

fn saw_delta(frames: &Frames, text: &str) -> bool {
    frames
        .values
        .lock()
        .unwrap()
        .iter()
        .any(|frame| frame["content"] == text)
}

async fn drive_until(
    stream: &mut BoxFut<'_, Result<TurnCompletion, TurnStreamError>>,
    ready: impl Fn() -> bool + Send + 'static,
) -> Result<()> {
    // Keep virtual time fixed while waiting for the real child to perform I/O.
    let ready = tokio::task::spawn_blocking(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready() {
            anyhow::ensure!(Instant::now() < deadline, "fixture never reached its phase");
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok::<_, anyhow::Error>(())
    });
    tokio::select! {
        biased;
        _ = stream => anyhow::bail!("the turn ended before the expected phase"),
        result = ready => result?,
    }
}

struct ClosedOutput(AtomicUsize);

impl WsSender for ClosedOutput {
    fn send(&self, _frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Err(WsSendRefused) })
    }

    fn close(&self, _code: u16, _reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn agy_reports_typed_output_refusal_after_one_send() -> Result<()> {
    let fixture = Fixture::new(concat!(
        "launch 1\n",
        "expect-stdin-json {\"event\":\"user\",\"message\":{\"content\":\"/fixture message\"}}\n",
        "stdout {\"event\":\"step_update\",\"step_update\":{\"conversation_id\":\"provider-id\",\"step_index\":1,\"state\":\"ACTIVE\",\"step_type\":\"agent_response\",\"text_delta\":\"refused output\"}}\n",
        "sleep 60000\nexit 0\n",
    ))?;
    let request = request();
    let mut launch = fixture.launch();
    launch.agy_hook_proof = Some(fixture.proof(&request.target)?);
    let hosts = fixture.hosts(&request.target, launch);
    let output = Arc::new(ClosedOutput(AtomicUsize::new(0)));

    let result = stream_directly(&hosts, &request, output.clone()).await?;

    assert!(matches!(result, Err(TurnStreamError::OutputClosed)));
    assert_eq!(output.0.load(Ordering::SeqCst), 1);
    assert!(Record::read(&fixture.records, 2).is_none());
    Ok(())
}

#[tokio::test]
async fn agy_dropping_the_process_lease_reaps_without_registry_cleanup() -> Result<()> {
    let fixture = Fixture::new("launch *\nexit 125\n")?;
    fs::write(
        &fixture.executable,
        concat!(
            "#!/bin/sh\n",
            "printf '%s' \"$$\" > child-pid.tmp\n",
            "/bin/mv child-pid.tmp child-pid\n",
            "exec /bin/sleep 60\n",
        ),
    )?;
    let request = request();
    let mut launch = fixture.launch();
    launch.agy_hook_proof = Some(fixture.proof(&request.target)?);
    fixture
        .host
        .start(&request, launch)
        .await
        .map_err(anyhow::Error::msg)?;
    wait_for_marker(&fixture.cwd.join("child-pid")).await?;
    let slot = fixture
        .host
        .slot(&request.target)
        .context("AGY child slot")?;
    let (mut active, _) = slot.begin().await.context("active AGY child")?;
    let mut record = Vec::new();
    assert!(
        tokio::time::timeout(
            Duration::from_millis(50),
            active.process().read_record(&mut record),
        )
        .await
        .is_err(),
        "the child must be blocked on stdout when the lease is dropped"
    );
    drop(active);
    assert_fixture_child_reaped(&fixture).await
}

#[tokio::test]
async fn agy_dropping_stream_during_stdout_read_reaps_child() -> Result<()> {
    let next = drop_stream_and_restart(false).await?;
    assert_eq!(next.sdk_session_id, "new-provider-id");
    Ok(())
}

#[tokio::test]
async fn agy_dropping_stream_during_stdin_write_reaps_child() -> Result<()> {
    let next = drop_stream_and_restart(true).await?;
    assert_eq!(next.sdk_session_id, "new-provider-id");
    Ok(())
}

async fn drop_stream_and_restart(block_write: bool) -> Result<TurnCompletion> {
    let pending_read = concat!(
        "launch 1\n",
        "expect-stdin-json {\"event\":\"user\",\"message\":{\"content\":\"/fixture message\"}}\n",
        "write prompt-read yes\n",
        "sleep 60000\nexit 0\n",
    );
    let fresh_turn = concat!(
        "launch *\n",
        "expect-stdin-json {\"event\":\"user\",\"message\":{\"content\":\"Next prompt\"}}\n",
        "stdout {\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"conversation_id\":\"new-provider-id\"}}\n",
    );
    let script = if block_write {
        fresh_turn.to_owned()
    } else {
        format!("{pending_read}{fresh_turn}")
    };
    let mut fixture = Fixture::new(&script)?;
    let driver = fixture.executable.with_extension("driver");
    fs::rename(&fixture.executable, driver)?;
    let read_script = "#!/bin/sh\nprintf '%s' \"$$\" > child-pid\nexec \"$0.driver\" \"$@\"\n";
    let write_script = concat!(
        "#!/bin/sh\n",
        "if [ -f prompt-byte ]; then exec \"$0.driver\" \"$@\"; fi\n",
        "printf '%s' \"$$\" > child-pid\n",
        "/bin/dd bs=1 count=1 of=prompt-byte 2>/dev/null || exit 125\n",
        "exec /bin/sleep 60\n",
    );
    fs::write(
        &fixture.executable,
        if block_write {
            write_script
        } else {
            read_script
        },
    )?;
    fs::set_permissions(&fixture.executable, fs::Permissions::from_mode(0o700))?;
    fixture.host = Arc::new(Host::for_test(
        fixture.executable.clone(),
        fixture.environment.clone(),
        None,
    ));
    let mut request = request();
    if block_write {
        request.content = "x".repeat(4 * 1024 * 1024);
    }
    let mut launch = fixture.launch();
    launch.agy_hook_proof = Some(fixture.proof(&request.target)?);
    let hosts = fixture.hosts(&request.target, launch);
    let session = hosts.prepare(&request).await.map_err(anyhow::Error::msg)?;
    let sender = Arc::new(Frames::default());
    let hooks = direct_hooks(hosts.clone(), &request, sender.clone());
    let mut output = TurnOutput::new(Some(sender.as_ref()), &request, &session, &hooks);
    let mut stream = hosts.stream(&request, &mut output);
    let marker = fixture.cwd.join(if block_write {
        "prompt-byte"
    } else {
        "prompt-read"
    });
    let expected: &[u8] = if block_write { b"{" } else { b"yes" };
    let reached_pipe = async {
        while fs::read(&marker).as_deref().ok() != Some(expected) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            biased;
            _ = &mut stream => panic!("the stream ended before its pipe operation blocked"),
            () = reached_pipe => {}
        }
    })
    .await
    .context("the prompt never reached the fixture pipe")?;
    drop(stream);

    assert_fixture_child_reaped(&fixture).await?;
    assert!(sender.values.lock().unwrap().is_empty());
    request.request_id = "fresh".into();
    request.content = "Next prompt".into();
    let mut launch = fixture.launch();
    launch.agy_hook_proof = Some(fixture.proof(&request.target)?);
    let fresh_hosts = fixture.hosts(&request.target, launch);
    let next = stream_directly(&fresh_hosts, &request, sender)
        .await?
        .expect("the fresh launch must finish the next prompt");
    assert!(Record::read(&fixture.records, if block_write { 1 } else { 2 }).is_some());
    Ok(next)
}

async fn assert_fixture_child_reaped(fixture: &Fixture) -> Result<()> {
    let pid = fs::read_to_string(fixture.cwd.join("child-pid"))?
        .parse::<u32>()?
        .to_string();
    tokio::time::timeout(Duration::from_secs(5), async {
        while std::process::Command::new("/bin/kill")
            .args(["-0", &pid])
            .stderr(std::process::Stdio::null())
            .status()?
            .success()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok::<_, std::io::Error>(())
    })
    .await
    .context("AGY did not reap its child")??;
    Ok(())
}

#[tokio::test]
async fn agy_provider_loss_after_prompt_never_reconnects_in_that_turn() -> Result<()> {
    let fixture = Fixture::new(concat!(
        "launch 1\n",
        "expect-stdin-json {\"event\":\"user\",\"message\":{\"content\":\"<gobby-context>\\ncarried context\\n</gobby-context>\\n\\n/fixture message\"}}\n",
        "write first-prompt-seen yes\n",
        "stdout {\"event\":\"init\",\"conversation_id\":\"provider-id\",\"init\":{\"model\":\"fixture-model\"}}\n",
        "stderr provider-diagnostic-sentinel\n",
        "exit 2\n",
        "launch 2\n",
        "expect-stdin-json {\"event\":\"user\",\"message\":{\"content\":\"Next prompt\"}}\n",
        "stdout {\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"conversation_id\":\"provider-id\"}}\n",
        "sleep 60000\nexit 0\n",
    ))?;
    let request = request();
    let target = request.target.clone();
    let mut launch = fixture.launch();
    launch.agy_hook_proof = Some(fixture.proof(&target)?);
    let hosts = fixture.hosts(&target, launch);
    let runtime = ChatRuntime::default().with_turn_host(hosts.clone());
    let carried = queue_context(&runtime, &target);
    let output = Arc::new(Frames::default());

    run_turn(&runtime, &hosts, request.clone(), output.clone()).await?;

    assert_eq!(fs::read(fixture.cwd.join("first-prompt-seen"))?, b"yes");
    assert!(
        carried.lock().unwrap().is_empty(),
        "delivery was not acknowledged"
    );
    assert_one_error(&output);
    assert!(Record::read(&fixture.records, 1).is_some());
    assert!(
        Record::read(&fixture.records, 2).is_none(),
        "prompt was replayed"
    );
    hosts
        .end(&target, TurnEnd::Stop)
        .await
        .map_err(anyhow::Error::msg)?;

    let mut next = request;
    next.request_id = "next".into();
    next.content = "Next prompt".into();
    let mut launch = fixture.launch();
    launch.provider_resume_id = Some("provider-id".into());
    launch.agy_hook_proof = Some(fixture.proof(&target)?);
    let hosts = fixture.hosts(&target, launch);
    let runtime = ChatRuntime::default().with_turn_host(hosts.clone());
    let output = Arc::new(Frames::default());
    run_turn(&runtime, &hosts, next, output.clone()).await?;
    assert!(output.values.lock().unwrap().iter().any(|frame| {
        frame["type"] == "chat_stream"
            && frame["done"] == true
            && frame["sdk_session_id"] == "provider-id"
    }));
    let resumed = record(&fixture.records, 2).await?;
    assert!(
        resumed
            .argv
            .windows(2)
            .any(|args| args[0] == "--conversation" && args[1] == "provider-id")
    );
    assert!(Record::read(&fixture.records, 3).is_none());
    hosts
        .end(&target, TurnEnd::Stop)
        .await
        .map_err(anyhow::Error::msg)?;
    Ok(())
}

#[tokio::test]
async fn agy_broken_prompt_write_never_acknowledges_or_replays() -> Result<()> {
    let fixture = Fixture::new("launch *\nexit-after-stdin-byte\n")?;
    let mut request = request();
    request.content = "x".repeat(256 * 1024);
    let target = request.target.clone();
    let mut launch = fixture.launch();
    launch.agy_hook_proof = Some(fixture.proof(&target)?);
    let hosts = fixture.hosts(&target, launch);
    let runtime = ChatRuntime::default().with_turn_host(hosts.clone());
    let carried = queue_context(&runtime, &target);
    let output = Arc::new(Frames::default());

    run_turn(&runtime, &hosts, request, output.clone()).await?;

    assert_one_error(&output);
    assert_eq!(
        carried.lock().unwrap().len(),
        1,
        "a partial prompt was acknowledged"
    );
    let record = fixture.record().await?;
    assert!(record.stdin.is_none());
    assert!(Record::read(&fixture.records, 2).is_none());
    hosts
        .end(&target, TurnEnd::Stop)
        .await
        .map_err(anyhow::Error::msg)?;
    Ok(())
}

fn assert_one_error(output: &Frames) {
    let values = output.values.lock().unwrap();
    assert_eq!(
        values
            .iter()
            .filter(|frame| frame["type"] == "error")
            .count(),
        1
    );
    assert!(values.iter().all(|frame| frame["done"] != true));
    assert!(
        values
            .iter()
            .all(|frame| !frame.to_string().contains("provider-diagnostic-sentinel"))
    );
}
