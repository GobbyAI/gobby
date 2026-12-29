use gobby_core::process_identity::table::{is_alive, terminal_facts};
use tokio::time::{Instant, timeout, timeout_at};

use super::recovery::wait_for_record_within;
use super::*;
use crate::hosts::StopOutcome;
use crate::ws_turn::TurnHost;

#[tokio::test]
async fn configured_attach_deadline_retires_the_peer_before_retry() {
    for unconfirmed in [false, true] {
        let (workspace, rig, host, _) =
            fixture_with_timeout(false, "grok", Some(Duration::from_millis(750)));
        let root = &workspace.0;
        let notifications = root.join("attach-notifications");
        fs::write(&notifications, "").unwrap();
        host.stop_failures
            .store(2 * usize::from(unconfirmed), Ordering::SeqCst);
        let request = super::super::super::request("grok");
        let mut prepare = rig.hosts.prepare(&request);
        let attaching = root.join("attaching");
        tokio::select! {
            _ = &mut prepare => panic!("prepare returned before the attach test began"),
            _ = wait_for_record_within(&attaching, Duration::from_secs(12)) => {}
        }
        let result = timeout(Duration::from_secs(12), &mut prepare).await;
        fs::remove_file(&notifications).unwrap();
        if result.is_err() {
            let _ = timeout(Duration::from_secs(3), prepare).await;
            host.stop_failures.store(0, Ordering::SeqCst);
            host.stop(&target()).await.unwrap();
        }
        assert!(
            result
                .expect("attach notifications must not extend the deadline")
                .is_err()
        );
        let launches = || {
            fs::read_to_string(root.join("launches"))
                .unwrap()
                .lines()
                .count()
        };
        assert_eq!(launches(), 1);
        if unconfirmed {
            assert!(rig.hosts.prepare(&request).await.is_err());
            assert_eq!(launches(), 1);
        } else {
            assert!(matches!(
                host.stop(&target()).await.unwrap(),
                StopOutcome::AlreadyGone
            ));
        }
        rig.hosts.prepare(&request).await.unwrap();
        host.stop(&target()).await.unwrap();
        assert_eq!(launches(), 2);
    }
}

#[tokio::test]
async fn configured_attach_deadline_reaps_peer_after_prepare_is_dropped() {
    let (workspace, rig, host, _) =
        fixture_with_timeout(false, "grok", Some(Duration::from_millis(750)));
    let root = &workspace.0;
    fs::write(root.join("record-stop"), "").unwrap();
    let notifications = root.join("attach-notifications");
    fs::write(&notifications, "").unwrap();
    let request = super::super::super::request("grok");
    let mut prepare = rig.hosts.prepare(&request);
    let attaching = root.join("attaching");
    let pid = tokio::select! {
        _ = &mut prepare => panic!("prepare returned before the attach test began"),
        pid = wait_for_record_within(&attaching, Duration::from_secs(12)) => pid,
    };
    drop(prepare);

    let result = timeout(Duration::from_secs(12), host.stop(&target())).await;
    fs::remove_file(notifications).unwrap();
    if result.is_err() {
        host.stop(&target()).await.unwrap();
    }
    result.expect("Stop must join the expired attach").unwrap();
    let exits = fs::read_to_string(root.join("exits")).unwrap();
    assert!(exits.lines().any(|exit| exit == pid.trim()));
}

#[tokio::test]
async fn configured_stop_reaps_peer_that_ignores_stdin_eof_before_retry() {
    let (workspace, rig, host, _) = fixture_with_timeout(false, "grok", None);
    let root = &workspace.0;
    fs::write(root.join("record-stop"), "").unwrap();
    let ignore_eof = root.join("ignore-stdin-eof");
    fs::write(&ignore_eof, "").unwrap();
    let request = super::super::super::request("grok");
    rig.hosts.prepare(&request).await.unwrap();

    let outcome = host.stop(&target()).await;
    fs::remove_file(ignore_eof).unwrap();
    if outcome.is_err() {
        host.stop(&target()).await.unwrap();
    }
    assert!(matches!(
        outcome.expect("one Stop must confirm the EOF-resistant peer exited"),
        StopOutcome::Stopped
    ));
    let closed = fs::read_to_string(root.join("stdin-closed")).unwrap();
    let exits = fs::read_to_string(root.join("exits")).unwrap();
    assert_eq!(exits, closed);

    rig.hosts
        .end(&target(), crate::ws_turn::TurnEnd::Reset)
        .await
        .unwrap();
    rig.hosts.prepare(&request).await.unwrap();
    host.stop(&target()).await.unwrap();
    let launches = fs::read_to_string(root.join("launches")).unwrap();
    assert_eq!(launches.lines().count(), 2);
}

#[tokio::test]
async fn configured_stop_leaves_eof_responsive_peer_unsignalled() {
    let (workspace, rig, host, _) = fixture_with_timeout(false, "grok", None);
    let root = &workspace.0;
    fs::write(root.join("record-stop"), "").unwrap();
    let request = super::super::super::request("grok");
    rig.hosts.prepare(&request).await.unwrap();

    assert!(matches!(
        host.stop(&target()).await.unwrap(),
        StopOutcome::Stopped
    ));
    let closed = fs::read_to_string(root.join("stdin-closed")).unwrap();
    let exits = fs::read_to_string(root.join("exits")).unwrap();
    assert_eq!(exits, closed);
    assert!(!root.join("terminated").exists());
}

struct StartupStop {
    group_gone: bool,
    cleanup: StopOutcome,
    started: bool,
}

async fn stop_initializing_peer(release_during_stop: bool) -> StartupStop {
    let (workspace, rig, host, _) = fixture(false);
    let root = &workspace.0;
    fs::write(root.join("hold-initialize"), "").unwrap();
    fs::write(root.join("record-start-group"), "").unwrap();
    let hosts = rig.hosts.clone();
    let preparing =
        tokio::spawn(async move { hosts.prepare(&super::super::super::request("grok")).await });
    wait_for_record_within(&root.join("initializing"), Duration::from_secs(12)).await;
    let pids: Vec<u32> = fs::read_to_string(root.join("startup-group"))
        .unwrap()
        .split_whitespace()
        .map(|pid| pid.parse().unwrap())
        .collect();
    let &[peer, child] = pids.as_slice() else {
        panic!("expected the fixture peer and its descendant");
    };
    let group = terminal_facts(peer).expect("live fixture peer").pgid;
    assert_eq!(terminal_facts(child).expect("live descendant").pgid, group);

    let identity = target();
    let cutoff = Instant::now() + Duration::from_secs(2);
    let mut stopping = host.stop_serving(&identity, cutoff);
    let stopped = if release_during_stop {
        match timeout(Duration::from_millis(100), &mut stopping).await {
            Ok(outcome) => Ok(outcome),
            Err(_) => {
                fs::write(root.join("release-initialize"), "").unwrap();
                timeout_at(cutoff, &mut stopping).await
            }
        }
    } else {
        timeout_at(cutoff, &mut stopping).await
    };
    let group_gone = pids
        .iter()
        .all(|&pid| !is_alive(pid) || terminal_facts(pid).is_some_and(|facts| facts.pgid != group));

    // Release the scripted startup and let the original owner reap even on RED.
    drop(stopping);
    fs::write(root.join("release-initialize"), "").unwrap();
    let started = timeout(Duration::from_secs(6), preparing)
        .await
        .expect("fixture startup settles after release")
        .expect("join fixture startup");
    let cleanup = timeout(Duration::from_secs(12), host.stop(&identity))
        .await
        .expect("fixture cleanup settles")
        .expect("fixture cleanup confirms exit");

    stopped
        .expect("serving stop finishes before the cutoff")
        .expect("serving stop confirms process-group exit");
    StartupStop {
        group_gone,
        cleanup,
        started: started.is_ok(),
    }
}

#[tokio::test]
async fn serving_stop_confirms_group_exit_while_acp_initialization_is_hung() {
    let result = stop_initializing_peer(false).await;
    assert!(result.group_gone, "provider group survived serving stop");
    assert!(matches!(result.cleanup, StopOutcome::AlreadyGone));
    assert!(!result.started, "interrupted startup published a provider");
}

#[tokio::test]
async fn serving_stop_leaves_no_acp_peer_when_initialization_is_released() {
    let result = stop_initializing_peer(true).await;
    assert!(result.group_gone, "provider group survived serving stop");
    assert!(matches!(result.cleanup, StopOutcome::AlreadyGone));
}

#[tokio::test]
async fn serving_stop_refuses_the_next_acp_turn() {
    let (workspace, rig, host, _) = fixture(false);
    let root = &workspace.0;
    fs::write(root.join("send-content"), "").unwrap();
    fs::write(root.join("send-result"), "").unwrap();
    send_turn(&rig, TURN).await;
    let mut frames = Vec::new();
    rig.receive_frames(&mut frames, |frame| {
        frame["request_id"] == TURN && frame["done"] == true
    })
    .await
    .expect("the original ACP turn finishes");

    let cutoff = Instant::now() + Duration::from_secs(4);
    let stopped = timeout_at(cutoff, rig.runtime.shutdown_chats(cutoff, false)).await;
    send_turn(&rig, "after-serving-stop").await;
    let received = rig
        .receive_frames(&mut frames, |frame| {
            frame["request_id"] == "after-serving-stop" && frame["type"] == "chat_error"
        })
        .await;
    host.stop(&target()).await.expect("clean up fixture peer");

    stopped.expect("serving shutdown finishes before the cutoff");
    received.expect("the late turn receives a refusal");
    assert!(frames.iter().any(|frame| {
        frame["request_id"] == "after-serving-stop"
            && frame["code"] == "CHAT_SHUTTING_DOWN"
            && frame["error"] == crate::ws_retirement::INTAKE_CLOSED
    }));
    assert_eq!(
        fs::read_to_string(root.join("launches"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}
