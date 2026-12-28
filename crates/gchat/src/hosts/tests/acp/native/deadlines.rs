use tokio::time::timeout;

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
