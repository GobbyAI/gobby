use super::*;

#[test]
fn host_gobby_home_resolves_blank_current_user_and_absolute_paths() {
    let home = tempfile::tempdir().unwrap();
    let absolute = home.path().join("custom");
    for (configured, expected) in [
        (None, home.path().join(".gobby")),
        (Some("".as_ref()), home.path().join(".gobby")),
        (
            Some(" \t\u{2003}\u{1c}".as_ref()),
            home.path().join(".gobby"),
        ),
        (Some("~".as_ref()), home.path().to_owned()),
        (Some("~/custom".as_ref()), absolute.clone()),
        (Some(absolute.as_os_str()), absolute.clone()),
    ] {
        assert_eq!(
            resolve_gobby_home(configured, || Some(home.path().to_owned())),
            Some(expected),
            "GOBBY_HOME={configured:?}",
        );
    }
}

#[test]
fn api_key_ignores_the_socket_directory() {
    let root = tempfile::tempdir().expect("tempdir");
    let socket_dir = root.path().join("gterm-host");
    let gobby_home = root.path().join("gobby-home");
    fs::create_dir_all(&socket_dir).expect("socket dir");
    fs::create_dir_all(&gobby_home).expect("gobby home");
    fs::write(socket_dir.join("bootstrap.yaml"), "api_key: socket-key\n").expect("socket key");
    fs::write(gobby_home.join("bootstrap.yaml"), "api_key: home-key\n").expect("home key");

    assert_eq!(
        read_api_key_from(Some(gobby_home.as_path())),
        Some("home-key".into())
    );
}

#[test]
fn api_key_reads_bootstrap_fresh() {
    let root = tempfile::tempdir().expect("tempdir");
    let gobby_home = root.path().join("gobby-home");
    fs::create_dir_all(&gobby_home).expect("gobby home");
    for key in ["first-key", "second-key"] {
        fs::write(
            gobby_home.join("bootstrap.yaml"),
            format!("api_key: ' {key} '\n"),
        )
        .expect("home key");
        assert_eq!(
            read_api_key_from(Some(gobby_home.as_path())),
            Some(key.into())
        );
    }
}

#[test]
fn api_key_is_absent_without_a_usable_bootstrap_key() {
    let root = tempfile::tempdir().expect("tempdir");
    let gobby_home = root.path().join("gobby-home");
    fs::create_dir_all(&gobby_home).expect("gobby home");
    assert_eq!(read_api_key_from(None), None);
    assert_eq!(read_api_key_from(Some(gobby_home.as_path())), None);
    for content in [
        "",
        "api_key: ''\n",
        "api_key: 123\n",
        "api_key: [\n",
        "api_key: null\n",
    ] {
        fs::write(gobby_home.join("bootstrap.yaml"), content).expect("bootstrap");
        assert_eq!(read_api_key_from(Some(gobby_home.as_path())), None);
    }
}

#[cfg(all(unix, feature = "vt-engine"))]
async fn frame_grant_fixture() -> (
    Arc<state::HostState>,
    tokio::sync::mpsc::Receiver<bytes::Bytes>,
    u64,
    u64,
) {
    use crate::protocol::RenderEncoding;
    let (shutdown, _) = tokio::sync::watch::channel(false);
    let state = state::HostState::new(
        config::HostConfig::default(),
        "control".into(),
        "epoch".into(),
        image::PinnedImage::for_tests(),
        1,
        shutdown,
    );
    state::insert_native_slot(&state, "native", 24, 80).await;
    let (runtime, received) = crate::pane::PaneRuntime::test_with_channel(80, 24);
    {
        let mut inner = state.inner.lock().await;
        let identity = inner.by_host_id["native"].clone();
        inner.terminals.get_mut(&identity).unwrap().child =
            Some(spawn::PreparedChild::from_test_runtime(runtime));
    }
    let (a, _) = state
        .attach("native", None, RenderEncoding::TerminalAnsi, 24, 80)
        .await
        .unwrap();
    let (b, _) = state
        .attach("native", None, RenderEncoding::TerminalAnsi, 24, 80)
        .await
        .unwrap();
    (state, received, a, b)
}

#[cfg(all(unix, feature = "vt-engine"))]
#[tokio::test]
async fn native_input_reaches_the_pty_from_every_attached_stream_without_a_grant() {
    use write::NativeInput;
    let (state, mut received, a, b) = frame_grant_fixture().await;
    let cursor = state.events.cursor().await;
    state
        .frame_input(Some(b), NativeInput::Bytes(b"from-b".to_vec()))
        .await
        .expect("an attached stream types with no grant");
    state
        .frame_input(Some(a), NativeInput::Paste("from-a".into()))
        .await
        .expect("a second attached stream types with no grant");
    assert_eq!(received.try_recv().unwrap().as_ref(), b"from-b");
    assert_eq!(received.try_recv().unwrap().as_ref(), b"from-a");
    assert_ne!(state.events.cursor().await, cursor, "input emits activity");
    assert_eq!(
        state
            .frame_input(None, NativeInput::Bytes(b"x".to_vec()))
            .await,
        Err("attach_required")
    );
}

#[cfg(all(unix, feature = "vt-engine"))]
#[tokio::test]
async fn bind_name_is_unique_per_slot_and_freed_when_its_stream_renames() {
    let (state, _received, a, b) = frame_grant_fixture().await;
    state.bind_attachment(a, "holder".into()).await.unwrap();
    assert_eq!(
        state.bind_attachment(b, "holder".into()).await,
        Err("attachment_already_bound")
    );
    state
        .bind_attachment(a, "another-label".into())
        .await
        .unwrap();
    state
        .bind_attachment(b, "holder".into())
        .await
        .expect("renaming frees the old name");
}

#[cfg(all(unix, feature = "vt-engine"))]
#[tokio::test]
async fn exhausted_host_attachment_identifiers_fail_closed() {
    let (state, _, _, _) = frame_grant_fixture().await;
    state.inner.lock().await.next_attachment = u64::MAX;
    assert!(matches!(
        state
            .attach(
                "native",
                None,
                crate::protocol::RenderEncoding::TerminalAnsi,
                24,
                80
            )
            .await,
        Err("capacity")
    ));
}

#[test]
fn socket_path_byte_limit_has_actionable_diagnostics() {
    let limit = if cfg!(any(target_os = "linux", target_os = "android")) {
        107
    } else {
        103
    };
    let at_limit = std::path::PathBuf::from("x".repeat(limit));
    super::check_socket_path(&at_limit).expect("at-limit path is valid");
    // Character count differs from the encoded pathname length.
    let over_limit = std::path::PathBuf::from(format!("{}é", "x".repeat(limit - 1)));
    let error = super::check_socket_path(&over_limit).expect_err("over-limit path");
    let message = error.to_string();
    assert!(
        message.contains(&over_limit.display().to_string()),
        "{message}"
    );
    assert!(
        message.contains(&format!("{} bytes", limit + 1)),
        "{message}"
    );
    assert!(
        message.contains(&format!("limit {limit} bytes")),
        "{message}"
    );
    assert!(message.contains("terminal_host.socket_dir"), "{message}");
}

#[cfg(all(unix, feature = "vt-engine"))]
#[tokio::test]
async fn frame_attach_allocators_refuse_while_the_upgrade_gate_is_held() {
    use crate::protocol::RenderEncoding;
    let (state, _, _, _) = frame_grant_fixture().await;
    // The upgrade holds the write gate from admission through exec or rollback.
    // Every attachment allocator must refuse while it is held, so a late
    // allocation can never be missing from the captured next_attachment.
    let gate = Arc::clone(&state.mutation_gate)
        .try_write_owned()
        .expect("upgrade gate");
    let before = state.inner.lock().await.next_attachment;
    assert_eq!(
        state
            .attach("native", None, RenderEncoding::TerminalAnsi, 24, 80)
            .await
            .err(),
        Some("host_upgrading")
    );
    assert_eq!(
        state.inner.lock().await.next_attachment,
        before,
        "a refused attach must not consume an identifier"
    );
    drop(gate);
    assert!(state
        .attach("native", None, RenderEncoding::TerminalAnsi, 24, 80)
        .await
        .is_ok());
}

#[test]
fn pidfile_write_does_not_recreate_a_removed_socket_dir() {
    let root = tempfile::tempdir().expect("tempdir");
    let socket_dir = root.path().join("gterm-host");
    let removed_dir = root.path().join("gterm-host.removed");
    fs::create_dir_all(&socket_dir).expect("socket dir");
    fs::rename(&socket_dir, &removed_dir).expect("remove socket dir during startup");

    let error = write_pidfile(&socket_dir.join(PID_FILE), 4242)
        .expect_err("a pidfile write must not resurrect a removed socket dir");

    assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
    assert!(
        !socket_dir.exists(),
        "the removed socket dir must stay removed so the ticker can shut the host down"
    );
}
#[test]
fn retired_host_arguments_are_consumed_only_during_resume() {
    for flag in [
        "--max-attached-terminals",
        "--tmux-attach-history-lines",
        "--tmux-attach-history-max-bytes",
        "--tmux-poll-interval-ms",
        "--tmux-poll-backoff-ceiling-ms",
    ] {
        let parse =
            |args: &[&str]| super::HostArgs::from_args(args.iter().map(|s| (*s).to_owned()));
        assert!(
            parse(&[flag, "150"]).is_err(),
            "fresh start accepted {flag}"
        );
        for args in [
            vec![flag, "150", "--resume-state", "/tmp/handover.json"],
            vec!["--resume-state", "/tmp/handover.json", flag, "150"],
        ] {
            assert!(parse(&args).is_ok(), "resume rejected {args:?}");
        }
        assert!(parse(&["--probe-resume", "1", flag, "150"]).is_err());
        assert!(parse(&["--resume-state", "/tmp/handover.json", flag]).is_err());
    }
}
