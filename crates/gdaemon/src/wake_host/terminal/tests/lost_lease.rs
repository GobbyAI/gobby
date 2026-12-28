//! A lost lease and a wake held by pane focus: nothing more is typed, and the hold survives.

use gobby_core::write_fence::WriteFence;

use super::*;

const DEPLOYMENT: &str = "lostwakefixture1";

/// Arms the rig's pool with a fence of its own deployment row, and returns that fence.
async fn arm(rig: &Rig) -> Result<WriteFence> {
    rig.hub
        .pool
        .get()
        .await?
        .execute(
            "INSERT INTO deployment_runtime
                 (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ($1, 1, 'fixture')",
            &[&DEPLOYMENT],
        )
        .await?;
    Ok(rearm(rig))
}

/// Binds a fence that no loss has marked, as a new acquisition does.
fn rearm(rig: &Rig) -> WriteFence {
    let fence = WriteFence::new(DEPLOYMENT, 1);
    rig.hub.pool.rebind_fence(fence.clone());
    fence
}

async fn held(rig: &Rig, terminal: Uuid, session: Uuid) -> bool {
    rig.host()
        .focus_holds
        .lock()
        .await
        .get(&terminal)
        .is_some_and(|sessions| sessions.contains_key(&session))
}

/// A focus release after the loss types nothing and keeps the wake; the same release under a
/// live lease sends it once.
#[tokio::test]
async fn a_focus_release_after_the_loss_keeps_the_wake_held() -> Result<()> {
    let rig = Rig::new().await?;
    let dispatcher = LiveWakeDispatcher::default();
    let (session, terminal) = rig.seat(700).await?;
    let fence = arm(&rig).await?;
    rig.pane.focus(terminal, true).await;
    withhold(&rig, &dispatcher, session).await?;
    rig.pane.focus(terminal, false).await;

    fence.mark_lost();
    rig.release(&dispatcher, terminal).await;
    assert!(rig.pane.writes().is_empty(), "{:?}", rig.pane.writes());
    assert!(held(&rig, terminal, session).await, "the wake stays held");

    rearm(&rig);
    rig.release(&dispatcher, terminal).await;
    assert_eq!(rig.pane.writes(), wake_typed());
    assert!(!held(&rig, terminal, session).await);
    Ok(())
}

/// A loss between a released wake's text and its Enter: no Enter follows, and the wake stays
/// held until a release under a live lease presses that Enter alone.
#[tokio::test]
async fn a_loss_between_text_and_enter_types_no_enter() -> Result<()> {
    let rig = Rig::new().await?;
    let dispatcher = LiveWakeDispatcher::default();
    let (session, terminal) = rig.seat(710).await?;
    let fence = arm(&rig).await?;
    rig.pane.focus(terminal, true).await;
    withhold(&rig, &dispatcher, session).await?;
    rig.pane.focus(terminal, false).await;

    Pane::arm(&rig.pane.after_paste, Interrupt::HoldTurn);
    let mut release = pin!(unconstrained(rig.release(&dispatcher, terminal)));
    until(
        "the released wake pauses between its text and Enter",
        &rig.pane.turn_held,
        &mut release,
    )
    .await?;
    assert_eq!(rig.pane.kinds(), [Kind::Text]);
    fence.mark_lost();
    rig.pane.turn_resumed.notify_one();
    stage("the release ends", release).await?;
    assert_eq!(rig.pane.kinds(), [Kind::Text], "no Enter follows the loss");
    assert!(held(&rig, terminal, session).await, "the wake stays held");

    rearm(&rig);
    rig.release(&dispatcher, terminal).await;
    assert_eq!(rig.pane.writes(), wake_typed(), "the Enter goes alone");
    Ok(())
}
