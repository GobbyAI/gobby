use std::cell::RefCell;
use std::ffi::OsStr;
use std::future::{Future, pending, poll_fn};
use std::pin::{Pin, pin};
use std::task::Poll;
use std::time::Duration;

use tokio::time::{Instant, advance, timeout};

use super::super::transport::{ShutdownStep, next_shutdown_step};
use super::reader::await_control_response;
use super::{CLOSE_STEPS, ClaudeCallbacks, ClaudeClient, ClaudeLaunchOptions, ClientError};

const LAST_TICK: Duration = Duration::from_millis(1);
const CONTROL_DEADLINE: Duration = Duration::from_secs(60);
const CLOSE_GRACE: Duration = Duration::from_secs(5);

fn send(_: impl Send) {}

/// Does not compile when a caller could not move these futures between threads.
const _: fn(ClaudeLaunchOptions, ClaudeCallbacks, &ClaudeClient) = |options, callbacks, client| {
    send(ClaudeClient::connect(options, callbacks));
    send(client.disconnect());
};

async fn poll_once<F: Future>(mut future: Pin<&mut F>) -> Poll<F::Output> {
    poll_fn(|context| Poll::Ready(future.as_mut().poll(context))).await
}

async fn reply_deadline(
    subtype: &str,
    initialize_override: Option<&OsStr>,
    deadline: Duration,
) -> Result<(), String> {
    let mut reply = pin!(await_control_response(
        pending(),
        subtype,
        initialize_override
    ));
    assert!(poll_once(reply.as_mut()).await.is_pending());
    advance(deadline - LAST_TICK).await;
    assert!(
        poll_once(reply.as_mut()).await.is_pending(),
        "{subtype} must still accept a reply immediately before {deadline:?}"
    );
    advance(LAST_TICK).await;
    let at_deadline = poll_once(reply.as_mut()).await;
    let message = format!("Control request timeout: {subtype}");
    match at_deadline {
        Poll::Ready(Err(ClientError::Timeout(detail))) if detail == message => Ok(()),
        other => Err(format!(
            "{subtype} must time out at {deadline:?}: {other:?}"
        )),
    }
}

#[tokio::test(start_paused = true)]
async fn claude_controls_time_out_at_sixty_seconds() {
    for subtype in ["interrupt", "set_model", "set_permission_mode"] {
        assert_eq!(
            reply_deadline(subtype, None, CONTROL_DEADLINE).await,
            Ok(())
        );
    }
}

#[tokio::test(start_paused = true)]
async fn claude_initialize_timeout_has_a_sixty_second_floor() {
    for value in [None, Some(OsStr::new("59999"))] {
        assert_eq!(
            reply_deadline("initialize", value, CONTROL_DEADLINE).await,
            Ok(())
        );
    }
}

#[tokio::test(start_paused = true)]
async fn claude_initialize_can_use_a_longer_parent_environment_deadline() {
    assert_eq!(
        reply_deadline(
            "initialize",
            Some(OsStr::new("72500")),
            Duration::from_millis(72_500),
        )
        .await,
        Ok(())
    );
}

#[tokio::test(start_paused = true)]
async fn claude_close_waits_five_seconds_for_each_shutdown_phase() {
    use ShutdownStep::{CloseStdin, Kill, Terminate, Wait};

    let began = Instant::now();
    let actions = RefCell::new(Vec::new());
    let elapsed_waits = RefCell::new(Vec::new());
    let mut shutdown = pin!(async {
        let mut steps = CLOSE_STEPS.into_iter();
        let mut exited = false;
        while let Some(step) = next_shutdown_step(&mut steps, exited) {
            match step {
                CloseStdin | Terminate | Kill => actions.borrow_mut().push((began.elapsed(), step)),
                Wait(Some(limit)) => {
                    timeout(limit, pending::<()>())
                        .await
                        .expect_err("the simulated child stays alive through the wait");
                    elapsed_waits.borrow_mut().push(began.elapsed());
                }
                // An eventual native reap after the three SDK wait windows is outside
                // the timed ladder. Finish the fake reap as soon as it is asked for.
                Wait(None) => exited = true,
            }
        }
    });
    assert!(poll_once(shutdown.as_mut()).await.is_pending());
    assert_eq!(*actions.borrow(), [(Duration::ZERO, CloseStdin)]);
    advance(CLOSE_GRACE - LAST_TICK).await;
    assert!(poll_once(shutdown.as_mut()).await.is_pending());
    assert_eq!(*actions.borrow(), [(Duration::ZERO, CloseStdin)]);
    advance(LAST_TICK).await;
    assert!(poll_once(shutdown.as_mut()).await.is_pending());
    assert_eq!(
        *actions.borrow(),
        [(Duration::ZERO, CloseStdin), (CLOSE_GRACE, Terminate)]
    );
    advance(CLOSE_GRACE - LAST_TICK).await;
    assert!(poll_once(shutdown.as_mut()).await.is_pending());
    assert_eq!(actions.borrow().len(), 2);
    advance(LAST_TICK).await;
    assert!(poll_once(shutdown.as_mut()).await.is_pending());
    assert_eq!(
        *actions.borrow(),
        [
            (Duration::ZERO, CloseStdin),
            (CLOSE_GRACE, Terminate),
            (CLOSE_GRACE * 2, Kill),
        ]
    );
    assert_eq!(*elapsed_waits.borrow(), [CLOSE_GRACE, CLOSE_GRACE * 2]);
    advance(CLOSE_GRACE - LAST_TICK).await;
    assert!(poll_once(shutdown.as_mut()).await.is_pending());
    assert_eq!(*elapsed_waits.borrow(), [CLOSE_GRACE, CLOSE_GRACE * 2]);
    advance(LAST_TICK).await;
    assert!(poll_once(shutdown.as_mut()).await.is_ready());
    assert_eq!(
        *elapsed_waits.borrow(),
        [CLOSE_GRACE, CLOSE_GRACE * 2, CLOSE_GRACE * 3]
    );
}
