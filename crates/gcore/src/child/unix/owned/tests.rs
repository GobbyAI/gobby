use std::future::{Future, poll_fn};
use std::os::fd::AsRawFd;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::task::Poll;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::time::timeout;

use super::{ChildError, LaunchReply, ReapDuty, StopLadder, StopState, Watched, read_reply};
use crate::child::{ChildSpec, StdioSpec, Watchdog};

const LIMIT: Duration = Duration::from_secs(10);

fn fixture() -> (Watched, UnixStream) {
    watchdog_fixture(false)
}

fn watchdog_fixture(kill: bool) -> (Watched, UnixStream) {
    let (owner, peer) = UnixStream::pair().expect("fixture control socket");
    #[cfg(not(target_os = "macos"))]
    let mut child = std::process::Command::new("/bin/cat")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("start a disposable fixture for the reap duty");
    #[cfg(target_os = "macos")]
    let mut child = super::super::spawn::Launch {
        program: std::ffi::OsStr::new("/bin/cat"),
        args: Vec::new(),
        env: std::collections::BTreeMap::new(),
        cwd: None,
        stdio: [StdioSpec::Piped, StdioSpec::Null, StdioSpec::Null],
        group: super::super::spawn::Group::Inherit,
        keep: None,
        file_size_default: false,
    }
    .spawn()
    .expect("start a disposable fixture for the reap duty");
    if kill {
        child.kill().expect("kill the fixture watchdog");
    }
    drop(child.stdin.take());
    let watched = Watched {
        channel: Some(owner),
        duty: ReapDuty::start(child).expect("fixture reap duty"),
        provider: None,
        stop: StopState::Unsent,
    };
    (watched, peer)
}

fn reply(confirmed: bool) -> Vec<u8> {
    let mut reply = serde_json::to_vec(&LaunchReply::Stopped { confirmed }).unwrap();
    reply.push(b'\n');
    reply
}

async fn read_stop(peer: &mut UnixStream) {
    let size = peer.read_u64().await.expect("stop request length");
    let mut frame = vec![0; usize::try_from(size).expect("fixture frame size")];
    peer.read_exact(&mut frame)
        .await
        .expect("stop request body");
    serde_json::from_slice::<crate::child::watchdog::StopRequest>(&frame)
        .expect("valid stop request");
}

#[tokio::test]
async fn checked_stop_reads_confirmation_after_an_unconfirmed_reply() {
    let (mut watched, mut peer) = fixture();
    let ladder = StopLadder::immediate_force(Duration::from_millis(100));
    let (result, ()) = timeout(LIMIT, async {
        tokio::join!(watched.stop_checked(ladder), async {
            read_stop(&mut peer).await;
            peer.write_all(&reply(false)).await.unwrap();
        })
    })
    .await
    .expect("first stop settles");
    assert_eq!(result, Err(ChildError::CleanupFailed));
    assert_eq!(
        timeout(LIMIT, watched.stop_checked(ladder))
            .await
            .expect("retry while unconfirmed settles"),
        Err(ChildError::CleanupFailed)
    );

    assert!(
        watched.channel.is_some(),
        "retry retains the same supervisor"
    );
    peer.write_all(&reply(true)).await.unwrap();
    timeout(LIMIT, watched.channel.as_ref().unwrap().readable())
        .await
        .expect("affirmative receipt becomes readable")
        .expect("watchdog socket is readable");
    assert_eq!(
        timeout(LIMIT, watched.stop_checked(ladder)).await.unwrap(),
        Ok(())
    );
    assert_eq!(watched.stop_checked(ladder).await, Ok(()));
    let mut extra = [0];
    assert_eq!(
        timeout(LIMIT, peer.read(&mut extra))
            .await
            .unwrap()
            .unwrap(),
        0,
        "no second stop request"
    );
}

#[tokio::test]
async fn owner_loss_keeps_the_read_side_open_until_the_watchdog_confirms() {
    let (mut watched, mut peer) = fixture();
    let send_receipt = async {
        assert_eq!(peer.read(&mut [0; 1]).await.unwrap(), 0);
        peer.write_all(&reply(false)).await.unwrap();
        peer.write_all(&reply(true)).await.unwrap();
    };
    let (result, ()) = timeout(LIMIT, async {
        tokio::join!(
            watched.finish_stop(StopLadder::immediate_force(Duration::ZERO)),
            send_receipt,
        )
    })
    .await
    .expect("owner loss and the final confirmation are observed");
    assert!(result.is_ok());
    assert!(matches!(watched.stop, StopState::Confirmed));
}

#[tokio::test]
async fn owner_loss_reads_confirmation_buffered_before_the_peer_exits() {
    let (mut watched, mut peer) = fixture();
    peer.write_all(&reply(true)).await.unwrap();
    drop(peer);
    timeout(
        LIMIT,
        watched.finish_stop(StopLadder::immediate_force(Duration::ZERO)),
    )
    .await
    .expect("the buffered receipt is readable")
    .expect("the buffered receipt confirms shutdown");
    assert!(matches!(watched.stop, StopState::Confirmed));
}

fn fixture_path() -> PathBuf {
    PathBuf::from(std::env::var_os("GOBBY_TEST_CHILD_FIXTURE").expect("nextest child fixture"))
}

async fn launch_watchdog() -> (Watched, std::process::ChildStdin) {
    let fixture = fixture_path();
    let cwd = tempfile::tempdir().unwrap();
    let spec = ChildSpec::new(&fixture, cwd.path())
        .args(["--stdio-echo", "7"])
        .stdin(StdioSpec::Piped);
    let (watched, (stdin, _, _)) = timeout(LIMIT, Watched::launch(spec, Watchdog::new(&fixture)))
        .await
        .expect("watchdog launch settles")
        .expect("launch watchdog and provider");
    (watched, stdin.expect("provider stdin"))
}

#[tokio::test]
async fn watchdog_sends_an_unasked_receipt_after_provider_exit() {
    let (mut watched, stdin) = launch_watchdog().await;
    drop(stdin);
    let status = timeout(LIMIT, watched.wait()).await.unwrap().unwrap();
    assert_eq!(status.code(), Some(7));
    let channel = watched.channel.as_mut().unwrap();
    let mut line = Vec::new();
    let receipt = timeout(LIMIT, read_reply(channel, &mut line))
        .await
        .unwrap();
    assert!(
        matches!(receipt, Ok(LaunchReply::Stopped { confirmed: true })),
        "watchdog sends proof without a request"
    );
}

#[tokio::test]
async fn watchdog_confirms_only_after_the_providers_descendant_is_gone() {
    let fixture = fixture_path();
    let cwd = tempfile::tempdir().unwrap();
    let spec = ChildSpec::new(&fixture, cwd.path()).args([
        std::ffi::OsStr::new("--exit-pipeless"),
        cwd.path().as_os_str(),
    ]);
    let (mut watched, _) = timeout(LIMIT, Watched::launch(spec, Watchdog::new(&fixture)))
        .await
        .expect("watchdog launch settles")
        .expect("launch watchdog and provider");
    let group = i32::try_from(watched.provider().unwrap()).unwrap();
    let mut line = Vec::new();
    let receipt = timeout(
        LIMIT,
        read_reply(watched.channel.as_mut().unwrap(), &mut line),
    )
    .await
    .expect("watchdog reports tree cleanup");
    assert!(matches!(
        receipt,
        Ok(LaunchReply::Stopped { confirmed: true })
    ));
    assert!(cwd.path().join("grandchild.pid").is_file());
    assert!(
        !super::super::group_alive(group),
        "receipt preceded tree cleanup"
    );
    assert!(watched.wait().await.unwrap().success());
}

#[tokio::test]
async fn watchdog_mirrors_provider_status_when_owner_cannot_read_receipt() {
    let (mut watched, stdin) = launch_watchdog().await;
    let owner = watched.channel.as_ref().unwrap();
    // SAFETY: the live socket owns the descriptor. Only close its receive half.
    assert_eq!(
        unsafe { libc::shutdown(owner.as_raw_fd(), libc::SHUT_RD) },
        0
    );
    drop(stdin);
    let status = timeout(LIMIT, watched.wait()).await.unwrap().unwrap();
    assert_eq!(status.code(), Some(7));
}

#[tokio::test]
async fn checked_stop_requires_a_receipt_after_watchdog_is_killed() {
    let (mut watched, peer) = watchdog_fixture(true);
    drop(peer);
    let status = watched.wait().await.expect("fixture watchdog exited");
    assert_eq!(status.signal(), Some(libc::SIGKILL));
    assert_eq!(
        watched
            .stop_checked(StopLadder::immediate_force(LIMIT))
            .await,
        Err(ChildError::CleanupFailed)
    );
}

#[tokio::test]
async fn checked_stop_accepts_a_buffered_receipt_after_the_peer_closes() {
    let (mut watched, mut peer) = fixture();
    peer.write_all(&reply(true)).await.unwrap();
    drop(peer);
    assert_eq!(
        watched
            .stop_checked(StopLadder::immediate_force(LIMIT))
            .await,
        Ok(())
    );
}

#[tokio::test]
async fn checked_stop_resumes_a_partially_read_reply_after_cancellation() {
    let (mut watched, mut peer) = fixture();
    let ladder = StopLadder::immediate_force(LIMIT);
    let affirmative = reply(true);
    let (prefix, suffix) = affirmative.split_at(affirmative.len() / 2);
    peer.write_all(prefix).await.unwrap();
    let owner = watched.channel.as_ref().unwrap();
    owner.writable().await.unwrap();
    owner.readable().await.unwrap();
    let pending = {
        let mut stop = std::pin::pin!(watched.stop_checked(ladder));
        poll_fn(|context| Poll::Ready(stop.as_mut().poll(context).is_pending())).await
    };
    assert!(pending, "a partial receipt cannot confirm shutdown");
    read_stop(&mut peer).await;
    peer.write_all(suffix).await.unwrap();
    assert_eq!(
        timeout(LIMIT, watched.stop_checked(ladder)).await.unwrap(),
        Ok(())
    );
    let mut extra = [0];
    assert_eq!(
        timeout(LIMIT, peer.read(&mut extra))
            .await
            .unwrap()
            .unwrap(),
        0,
        "retry sent another request"
    );
}

#[tokio::test]
async fn legacy_stop_reports_an_unconfirmed_reply_and_closes_its_channel() {
    let (mut watched, mut peer) = fixture();
    let (result, ()) = timeout(LIMIT, async {
        tokio::join!(watched.stop(StopLadder::immediate_force(LIMIT)), async {
            read_stop(&mut peer).await;
            peer.write_all(&reply(false)).await.unwrap();
        })
    })
    .await
    .expect("legacy stop settles");
    assert_eq!(result, Err(ChildError::CleanupFailed));
    let mut extra = [0];
    assert_eq!(peer.read(&mut extra).await.unwrap(), 0);
}
