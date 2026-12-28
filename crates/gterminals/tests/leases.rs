use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::Duration;

use futures_util::future::BoxFuture;
use gobby_terminals::leases::{
    Backend, Error, FocusObserver, Registry, Requester, Viewer, WriteAdmit,
};
use uuid::Uuid;

/// A fresh client connection bound to a fresh caller. Each attachment in a test
/// gets its own requester unless the test deliberately reuses one.
fn requester() -> Requester {
    Requester {
        connection: Uuid::new_v4(),
        caller: Uuid::new_v4(),
    }
}

fn drain<T>(events: &mut tokio::sync::mpsc::Receiver<T>) -> usize {
    let mut drained = 0;
    while events.try_recv().is_ok() {
        drained += 1;
    }
    drained
}

#[tokio::test]
async fn sizing_and_scroll_are_attachment_scoped() -> anyhow::Result<()> {
    let (registry, _events) = Registry::new(64);
    let terminal = Uuid::new_v4();
    let desktop_req = requester();
    let desktop = registry
        .attach(terminal, desktop_req, Viewer::Gclient, Backend::Native)
        .await?;
    let web_req = requester();
    let web = registry
        .attach(terminal, web_req, Viewer::Web, Backend::Native)
        .await?;
    registry.resize(desktop, desktop_req, 40, 120).await?;
    let watching = registry.resize(web, web_req, 20, 60).await?;
    assert!(!watching.applied);
    assert_eq!(watching.owner, Some(Viewer::Gclient));
    // With no holder, the web attachment never takes sizing from the gclient pane.
    assert_eq!(
        registry.snapshot(terminal).await.sizing_owner,
        Some(desktop.id)
    );
    assert_eq!(
        registry.resize(desktop, desktop_req, 45, 125).await?.owner,
        Some(Viewer::Gclient)
    );
    registry.set_viewport(desktop, desktop_req, 10, 30).await?;
    registry.set_viewport(web, web_req, 15, 35).await?;
    assert_eq!(
        registry
            .set_scroll(web, web_req, 30, 12)
            .await?
            .applied_rows,
        12
    );
    assert_eq!(
        registry
            .set_scroll(desktop, desktop_req, -4, 12)
            .await?
            .applied_rows,
        0
    );
    let desktop_view = registry.attachment(desktop).await?;
    let web_view = registry.attachment(web).await?;
    assert_eq!(desktop_view.viewport, Some((10, 30)));
    assert_eq!(web_view.viewport, Some((15, 35)));
    assert_eq!(web_view.scroll_offset, 12);
    let before = web_view;
    assert!(matches!(
        registry.resize(web, web_req, 0, 80).await,
        Err(Error::InvalidDimensions)
    ));
    assert_eq!(registry.attachment(web).await?, before);
    // The web attachment never owned sizing, so finalizing it re-elects nobody.
    let finalized = registry
        .finalize(web, web_req, "detach")
        .await?
        .expect("finalize web");
    assert!(finalized.sizing.is_none());
    assert_eq!(
        registry.snapshot(terminal).await.sizing_owner,
        Some(desktop.id)
    );
    let web_only = Uuid::new_v4();
    let first_req = requester();
    let first = registry
        .attach(web_only, first_req, Viewer::Web, Backend::Native)
        .await?;
    let second_req = requester();
    let second = registry
        .attach(web_only, second_req, Viewer::Web, Backend::Native)
        .await?;
    assert!(registry.resize(first, first_req, 10, 40).await?.applied);
    assert!(registry.resize(second, second_req, 20, 60).await?.applied);
    assert_eq!(
        registry.snapshot(web_only).await.sizing_owner,
        Some(second.id)
    );
    Ok(())
}

#[tokio::test]
async fn write_admission_is_generation_and_payload_bound() -> anyhow::Result<()> {
    let (registry, _events) = Registry::new(32);
    let terminal = Uuid::new_v4();
    let pane_req = requester();
    let pane = registry
        .attach(terminal, pane_req, Viewer::Gclient, Backend::Native)
        .await?;
    let observer_req = requester();
    let observer = registry
        .attach(terminal, observer_req, Viewer::Web, Backend::Native)
        .await?;
    // A web attachment without a holder is refused before any payload check.
    assert!(matches!(
        registry
            .admit_write(observer, observer_req, 0, 0, "input", b"a")
            .await,
        Err(Error::Held)
    ));
    assert_eq!(
        registry
            .admit_write(pane, pane_req, 0, 0, "input", b"a")
            .await?,
        WriteAdmit::New
    );
    assert_eq!(
        registry
            .admit_write(pane, pane_req, 0, 0, "input", b"a")
            .await?,
        WriteAdmit::JoinInflight
    );
    assert!(matches!(
        registry
            .admit_write(pane, pane_req, 0, 0, "input", b"b")
            .await,
        Err(Error::WriteConflict)
    ));
    assert!(matches!(
        registry
            .admit_write(pane, pane_req, 0, 0, "paste", b"a")
            .await,
        Err(Error::WriteConflict)
    ));
    registry
        .complete_write(pane, pane_req, 0, "written", None)
        .await?;
    assert_eq!(
        registry
            .admit_write(pane, pane_req, 0, 0, "input", b"a")
            .await?,
        WriteAdmit::Replay {
            outcome: "written".into(),
            reason: None
        }
    );
    registry.finalize(pane, pane_req, "detach").await?;
    assert!(matches!(
        registry
            .complete_write(pane, pane_req, 0, "written", None)
            .await,
        Err(Error::StaleAttachment)
    ));
    Ok(())
}

#[tokio::test]
async fn foreign_connection_cannot_admit_write() -> anyhow::Result<()> {
    let (registry, mut events) = Registry::new(32);
    let terminal = Uuid::new_v4();
    let owner = requester();
    let attachment = registry
        .attach(terminal, owner, Viewer::Gclient, Backend::Native)
        .await?;
    assert_eq!(
        registry
            .admit_write(attachment, owner, 0, 0, "input", b"a")
            .await?,
        WriteAdmit::New
    );
    drain(&mut events);

    // Same caller on a foreign connection, then same connection for a foreign caller.
    let foreign_connection = Requester {
        connection: Uuid::new_v4(),
        caller: owner.caller,
    };
    let foreign_caller = Requester {
        connection: owner.connection,
        caller: Uuid::new_v4(),
    };
    for intruder in [foreign_connection, foreign_caller] {
        assert!(matches!(
            registry.resize(attachment, intruder, 10, 40).await,
            Err(Error::StaleAttachment)
        ));
        assert!(matches!(
            registry.set_viewport(attachment, intruder, 10, 40).await,
            Err(Error::StaleAttachment)
        ));
        assert!(matches!(
            registry.set_scroll(attachment, intruder, 3, 10).await,
            Err(Error::StaleAttachment)
        ));
        assert!(matches!(
            registry
                .admit_write(attachment, intruder, 0, 1, "input", b"x")
                .await,
            Err(Error::StaleAttachment)
        ));
        assert!(matches!(
            registry
                .complete_write(attachment, intruder, 0, "forged", None)
                .await,
            Err(Error::StaleAttachment)
        ));
        assert!(matches!(
            registry.finalize(attachment, intruder, "detach").await,
            Err(Error::StaleAttachment)
        ));
    }

    // Refused operations change no state and publish no events.
    assert_eq!(drain(&mut events), 0);
    let view = registry.snapshot(terminal).await;
    assert_eq!(view.holder, None);
    assert_eq!(view.generation, 0);
    let attached = registry.attachment(attachment).await?;
    assert_eq!(attached.viewport, None);
    assert_eq!(attached.scroll_offset, 0);
    // The forged completion did not land, so seq 0 is still in flight.
    assert_eq!(
        registry
            .admit_write(attachment, owner, 0, 0, "input", b"a")
            .await?,
        WriteAdmit::JoinInflight
    );
    // The refused seq 1 reserved nothing.
    assert_eq!(
        registry
            .admit_write(attachment, owner, 0, 1, "input", b"x")
            .await?,
        WriteAdmit::New
    );

    // The owner's own operations still succeed.
    registry
        .complete_write(attachment, owner, 0, "written", None)
        .await?;
    assert_eq!(
        registry
            .admit_write(attachment, owner, 0, 0, "input", b"a")
            .await?,
        WriteAdmit::Replay {
            outcome: "written".into(),
            reason: None
        }
    );
    assert_eq!(
        registry.set_viewport(attachment, owner, 12, 50).await?,
        (12, 50)
    );
    assert!(registry.resize(attachment, owner, 12, 50).await?.applied);
    assert_eq!(
        registry
            .set_scroll(attachment, owner, 2, 10)
            .await?
            .applied_rows,
        2
    );
    assert!(
        registry
            .finalize(attachment, owner, "detach")
            .await?
            .is_some()
    );
    Ok(())
}

#[tokio::test]
async fn write_fingerprint_distinguishes_kind_payload_boundaries() -> anyhow::Result<()> {
    let (registry, _events) = Registry::new(32);
    let pane_req = requester();
    let pane = registry
        .attach(Uuid::new_v4(), pane_req, Viewer::Gclient, Backend::Native)
        .await?;
    assert_eq!(
        registry
            .admit_write(pane, pane_req, 0, 0, "input", b"x:ls")
            .await?,
        WriteAdmit::New
    );
    registry
        .complete_write(pane, pane_req, 0, "written", None)
        .await?;
    assert!(matches!(
        registry
            .admit_write(pane, pane_req, 0, 0, "input:x", b"ls")
            .await,
        Err(Error::WriteConflict)
    ));
    assert_eq!(
        registry
            .admit_write(pane, pane_req, 0, 0, "input", b"x:ls")
            .await?,
        WriteAdmit::Replay {
            outcome: "written".into(),
            reason: None,
        }
    );
    Ok(())
}

#[tokio::test]
async fn lifecycle_order_is_epoch_scoped() -> anyhow::Result<()> {
    let (registry, mut events) = Registry::new(32);
    let terminal = Uuid::new_v4();
    let attachment_req = requester();
    let attachment = registry
        .attach(terminal, attachment_req, Viewer::Web, Backend::Native)
        .await?;
    registry
        .finalize(attachment, attachment_req, "detach")
        .await?;
    let mut prior = 0;
    while let Ok(event) = events.try_recv() {
        assert_eq!(event.daemon_epoch, registry.epoch());
        assert_eq!(event.lifecycle_seq, prior + 1);
        assert_eq!(event.terminal_id, terminal);
        prior = event.lifecycle_seq;
    }
    assert_eq!(prior, 2);
    let (successor, mut new_events) = Registry::new(32);
    assert_ne!(successor.epoch(), registry.epoch());
    successor
        .attach(terminal, requester(), Viewer::Web, Backend::Native)
        .await?;
    let first = new_events.try_recv()?;
    assert_eq!(first.daemon_epoch, successor.epoch());
    assert_eq!(first.lifecycle_seq, 1);
    Ok(())
}

#[tokio::test]
async fn publication_failure_is_atomic_and_fail_closed() -> anyhow::Result<()> {
    for closed_queue in [false, true] {
        // The attach event fills the one-slot queue, so the next publication cannot reserve.
        let (registry, mut events) = Registry::new(1);
        let mut fault = registry.subscribe_fault();
        let terminal = Uuid::new_v4();
        let attachment_req = requester();
        let connection = attachment_req.connection;
        let attachment = registry
            .attach(terminal, attachment_req, Viewer::Web, Backend::Native)
            .await?;
        let before = registry.snapshot(terminal).await;
        if closed_queue {
            assert!(events.try_recv().is_ok());
            drop(events);
        }
        assert!(matches!(
            registry
                .finalize(attachment, attachment_req, "detach")
                .await,
            Err(Error::PublicationFault)
        ));
        assert_eq!(registry.snapshot(terminal).await, before);
        assert!(fault.has_changed()?);
        assert!(
            fault
                .borrow_and_update()
                .as_ref()
                .expect("fault closure signal")
                .connections
                .contains(&connection)
        );
        assert!(matches!(
            registry
                .set_viewport(attachment, attachment_req, 20, 80)
                .await,
            Err(Error::PublicationFault)
        ));
        assert!(matches!(
            registry.resize(attachment, attachment_req, 10, 40).await,
            Err(Error::PublicationFault)
        ));
        assert!(!fault.has_changed()?, "one fault path signals once");
    }
    Ok(())
}

#[tokio::test]
async fn publisher_loss_blocks_attachment_mutations() -> anyhow::Result<()> {
    let (registry, events) = Registry::new(16);
    let attachment_req = requester();
    let connection = attachment_req.connection;
    let terminal = Uuid::new_v4();
    let attachment = registry
        .attach(terminal, attachment_req, Viewer::Web, Backend::Native)
        .await?;
    let before = registry.snapshot(terminal).await;
    let mut fault = registry.subscribe_fault();
    drop(events);
    assert!(matches!(
        registry
            .set_viewport(attachment, attachment_req, 20, 80)
            .await,
        Err(Error::PublicationFault)
    ));
    assert_eq!(registry.snapshot(terminal).await, before);
    assert!(fault.has_changed()?);
    assert_eq!(
        fault
            .borrow_and_update()
            .as_ref()
            .expect("publisher fault")
            .connections,
        [connection].into()
    );
    assert!(matches!(
        registry.resize(attachment, attachment_req, 10, 40).await,
        Err(Error::PublicationFault)
    ));
    assert!(!fault.has_changed()?);
    Ok(())
}

#[tokio::test]
async fn write_window_is_bounded_and_evicted_sequences_expire() -> anyhow::Result<()> {
    let (registry, _events) = Registry::new(16);
    let pane_req = requester();
    let pane = registry
        .attach(Uuid::new_v4(), pane_req, Viewer::Gclient, Backend::Native)
        .await?;
    for seq in 0..64 {
        assert_eq!(
            registry
                .admit_write(pane, pane_req, 0, seq, "input", b"a")
                .await?,
            WriteAdmit::New
        );
    }
    assert!(matches!(
        registry
            .admit_write(pane, pane_req, 0, 64, "input", b"a")
            .await,
        Err(Error::WriteCapacity)
    ));
    registry
        .complete_write(pane, pane_req, 1, "written", None)
        .await?;
    assert!(matches!(
        registry
            .admit_write(pane, pane_req, 0, 64, "input", b"a")
            .await,
        Err(Error::WriteCapacity)
    ));
    registry
        .complete_write(pane, pane_req, 0, "refused", Some("backend unavailable"))
        .await?;
    assert_eq!(
        registry
            .admit_write(pane, pane_req, 0, 0, "input", b"a")
            .await?,
        WriteAdmit::Replay {
            outcome: "refused".into(),
            reason: Some("backend unavailable".into())
        }
    );
    assert_eq!(
        registry
            .admit_write(pane, pane_req, 0, 64, "input", b"a")
            .await?,
        WriteAdmit::New
    );
    assert!(matches!(
        registry
            .admit_write(pane, pane_req, 0, 0, "input", b"a")
            .await,
        Err(Error::WriteExpired)
    ));
    assert_eq!(
        registry
            .admit_write(pane, pane_req, 0, 65, "input", b"a")
            .await?,
        WriteAdmit::New
    );
    assert!(matches!(
        registry
            .admit_write(pane, pane_req, 0, 1, "input", b"a")
            .await,
        Err(Error::WriteExpired)
    ));
    Ok(())
}

#[tokio::test]
async fn attachment_validation_and_numeric_bounds_are_atomic() -> anyhow::Result<()> {
    let (registry, _events) = Registry::new(16);
    let token_req = requester();
    let token = registry
        .attach(Uuid::new_v4(), token_req, Viewer::Web, Backend::Native)
        .await?;
    let before = registry.attachment(token).await?;
    for (rows, cols) in [(1025, 1), (1, 1025), (1024, 1024), (i64::MAX, i64::MAX)] {
        assert!(matches!(
            registry.set_viewport(token, token_req, rows, cols).await,
            Err(Error::InvalidDimensions)
        ));
    }
    assert!(matches!(
        registry.set_scroll(token, token_req, i64::MIN, 10).await,
        Err(Error::SafeIntegerOverflow)
    ));
    assert!(matches!(
        registry
            .admit_write(token, token_req, 0, 1 << 53, "input", b"a")
            .await,
        Err(Error::SafeIntegerOverflow)
    ));
    assert_eq!(registry.attachment(token).await?, before);
    let mut stale = token;
    stale.generation += 1;
    let stale_req = token_req;
    assert!(matches!(
        registry.attachment(stale).await,
        Err(Error::StaleAttachment)
    ));
    assert!(matches!(
        registry.resize(stale, stale_req, 10, 40).await,
        Err(Error::StaleAttachment)
    ));
    assert!(matches!(
        registry.set_viewport(stale, stale_req, 10, 40).await,
        Err(Error::StaleAttachment)
    ));
    assert!(matches!(
        registry.set_scroll(stale, stale_req, 1, 10).await,
        Err(Error::StaleAttachment)
    ));
    assert!(matches!(
        registry
            .admit_write(stale, stale_req, 0, 0, "input", b"a")
            .await,
        Err(Error::StaleAttachment)
    ));
    assert!(matches!(
        registry
            .complete_write(stale, stale_req, 0, "written", None)
            .await,
        Err(Error::StaleAttachment)
    ));
    assert_eq!(registry.attachment(token).await?, before);
    Ok(())
}

#[tokio::test]
async fn last_viewer_finalize_releases_sizing_without_prior_owner() -> anyhow::Result<()> {
    for backend in [Backend::Native] {
        let (registry, _events) = Registry::new(16);
        let terminal = Uuid::new_v4();
        let first_req = requester();
        let first = registry
            .attach(terminal, first_req, Viewer::Web, backend)
            .await?;
        let last_req = requester();
        let last = registry
            .attach(terminal, last_req, Viewer::Web, backend)
            .await?;
        assert_eq!(registry.snapshot(terminal).await.sizing_owner, None);
        assert!(
            registry
                .finalize(first, first_req, "detach")
                .await?
                .expect("first finalize")
                .sizing
                .is_none()
        );
        let finalized = registry
            .finalize(last, last_req, "detach")
            .await?
            .expect("last finalize");
        let sizing = finalized
            .sizing
            .expect("last viewer must release backend sizing even without an owner");
        assert!(!sizing.applied);
        assert_eq!(sizing.owner, None);
        assert_eq!(sizing.rows, None);
        assert_eq!(sizing.cols, None);
        assert!(registry.finalize(last, last_req, "detach").await?.is_none());
    }
    Ok(())
}

/// Shutdown finalizes a web attachment that holds nothing, exactly once: the
/// second shutdown finalize finds the record already finalized.
#[tokio::test]
async fn shutdown_finalizes_a_web_attachment_once() -> anyhow::Result<()> {
    let (registry, _events) = Registry::new(32);
    let terminal = Uuid::new_v4();
    let req = requester();
    let attachment = registry
        .attach(terminal, req, Viewer::Web, Backend::Native)
        .await?;
    let finalized = registry
        .finalize_shutdown(attachment)
        .await?
        .expect("first finalize reports the attachment");
    assert!(!finalized.holder_lost);
    assert_eq!(registry.snapshot(terminal).await.holder, None);
    assert!(registry.finalize_shutdown(attachment).await?.is_none());
    Ok(())
}

/// A gclient pane holds no lease, so its operator writes are admitted with no
/// holder and at any generation. A web attachment without a holder is refused.
#[tokio::test]
async fn gclient_pane_holds_no_lease_and_its_writes_are_always_admitted() -> anyhow::Result<()> {
    let (registry, _events) = Registry::new(32);
    let terminal = Uuid::new_v4();
    let web_req = requester();
    let web = registry
        .attach(terminal, web_req, Viewer::Web, Backend::Native)
        .await?;
    let gclient_req = requester();
    let gclient = registry
        .attach(terminal, gclient_req, Viewer::Gclient, Backend::Native)
        .await?;
    assert_eq!(registry.snapshot(terminal).await.holder, None);

    // No holder: the gclient write is admitted; the web write is refused.
    assert_eq!(
        registry
            .admit_write(gclient, gclient_req, 0, 0, "input", b"a")
            .await?,
        WriteAdmit::New
    );
    assert!(matches!(
        registry
            .admit_write(web, web_req, 0, 0, "input", b"a")
            .await,
        Err(Error::Held)
    ));

    // The gclient write is admitted at a generation it never saw.
    assert_eq!(
        registry
            .admit_write(gclient, gclient_req, 7, 1, "input", b"b")
            .await?,
        WriteAdmit::New
    );
    assert_eq!(registry.snapshot(terminal).await.holder, None);
    Ok(())
}

/// The holder taking again keeps its generation. Only the holder's release
/// advances it, and that release clears the holder's focus.
#[tokio::test]
async fn retake_and_release_follow_the_holder() -> anyhow::Result<()> {
    let (registry, mut events) = Registry::new(32);
    let terminal = Uuid::new_v4();
    let (first_req, second_req) = (requester(), requester());
    let first = registry
        .attach(terminal, first_req, Viewer::Web, Backend::Native)
        .await?;
    let second = registry
        .attach(terminal, second_req, Viewer::Web, Backend::Native)
        .await?;
    drain(&mut events);

    let taken = registry.take_control(first, first_req, false).await?;
    assert!(taken.granted);
    assert_eq!((taken.generation, taken.displaced), (1, None));
    let again = registry.take_control(first, first_req, false).await?;
    assert!(again.granted);
    assert_eq!((again.generation, again.displaced), (1, None));
    let held = registry.take_control(second, second_req, false).await?;
    assert!(!held.granted);
    assert_eq!((held.reason.as_deref(), held.generation), (Some("held"), 1));

    // A release by a live attachment that holds nothing changes nothing.
    let released = registry.release_control(second, second_req).await?;
    assert!(!released.granted);
    assert_eq!(released.reason.as_deref(), Some("released"));
    assert_eq!(released.generation, 1);
    assert_eq!(registry.snapshot(terminal).await.holder, Some(first.id));
    assert!(matches!(
        registry.release_control(first, second_req).await,
        Err(Error::StaleAttachment)
    ));

    registry.set_focus(first, first_req, true).await?;
    let released = registry.release_control(first, first_req).await?;
    assert!(!released.granted);
    assert_eq!(released.reason.as_deref(), Some("released"));
    assert_eq!(released.generation, 2);
    assert_eq!(registry.snapshot(terminal).await.holder, None);
    assert!(!registry.focus_held(terminal).await);
    // None of these transitions displaced a holder, so none was published.
    assert_eq!(drain(&mut events), 0);
    Ok(())
}

/// A takeover publishes one `lease_lost` for the displaced holder, at the
/// generation the new holder got.
#[tokio::test]
async fn takeover_publishes_the_displaced_holder() -> anyhow::Result<()> {
    let (registry, mut events) = Registry::new(32);
    let terminal = Uuid::new_v4();
    let (first_req, second_req) = (requester(), requester());
    let first = registry
        .attach(terminal, first_req, Viewer::Web, Backend::Native)
        .await?;
    let second = registry
        .attach(terminal, second_req, Viewer::Web, Backend::Native)
        .await?;
    registry.take_control(first, first_req, false).await?;
    registry.set_focus(first, first_req, true).await?;
    drain(&mut events);

    let taken = registry.take_control(second, second_req, true).await?;
    assert!(taken.granted);
    assert_eq!((taken.generation, taken.displaced), (2, Some(first.id)));
    let lost = events.try_recv()?;
    assert_eq!(lost.kind, "lease_lost");
    assert_eq!(lost.attachment_id, first.id);
    assert_eq!((lost.generation, lost.holder), (2, Some(second.id)));
    assert_eq!(drain(&mut events), 0);
    assert!(!registry.focus_held(terminal).await);
    Ok(())
}

/// Only a web viewer takes the lease. A gclient is refused with the terminal's
/// current generation, and the holder stays.
#[tokio::test]
async fn gclient_take_is_refused_as_not_web_viewer() -> anyhow::Result<()> {
    let (registry, _events) = Registry::new(32);
    let terminal = Uuid::new_v4();
    let (web_req, gclient_req) = (requester(), requester());
    let web = registry
        .attach(terminal, web_req, Viewer::Web, Backend::Native)
        .await?;
    let gclient = registry
        .attach(terminal, gclient_req, Viewer::Gclient, Backend::Native)
        .await?;
    registry.take_control(web, web_req, false).await?;
    for takeover in [false, true] {
        let refused = registry
            .take_control(gclient, gclient_req, takeover)
            .await?;
        assert!(!refused.granted);
        assert_eq!(refused.reason.as_deref(), Some("not_web_viewer"));
        assert_eq!((refused.generation, refused.displaced), (1, None));
        assert_eq!(registry.snapshot(terminal).await.holder, Some(web.id));
    }
    Ok(())
}

/// Focus is held while any live attachment reports it, and only the owning
/// connection can change it.
#[tokio::test]
async fn focus_is_held_by_any_live_attachment() -> anyhow::Result<()> {
    let (registry, _events) = Registry::new(32);
    let terminal = Uuid::new_v4();
    let (web_req, gclient_req) = (requester(), requester());
    let web = registry
        .attach(terminal, web_req, Viewer::Web, Backend::Native)
        .await?;
    let gclient = registry
        .attach(terminal, gclient_req, Viewer::Gclient, Backend::Native)
        .await?;
    assert!(!registry.focus_held(terminal).await);
    assert!(matches!(
        registry.set_focus(web, gclient_req, true).await,
        Err(Error::StaleAttachment)
    ));
    assert!(!registry.focus_held(terminal).await);

    registry.set_focus(web, web_req, true).await?;
    registry.set_focus(gclient, gclient_req, true).await?;
    registry.set_focus(web, web_req, false).await?;
    assert!(registry.focus_held(terminal).await);
    registry.finalize(gclient, gclient_req, "detach").await?;
    assert!(!registry.focus_held(terminal).await);
    Ok(())
}

/// Relayed messages are numbered from 1 for each attachment, until it finalizes.
#[tokio::test]
async fn message_numbers_are_attachment_scoped() -> anyhow::Result<()> {
    let (registry, _events) = Registry::new(32);
    let terminal = Uuid::new_v4();
    let (first_req, second_req) = (requester(), requester());
    let first = registry
        .attach(terminal, first_req, Viewer::Web, Backend::Native)
        .await?;
    let second = registry
        .attach(terminal, second_req, Viewer::Web, Backend::Native)
        .await?;
    assert_eq!(registry.next_message_seq(first).await?, 1);
    assert_eq!(registry.next_message_seq(first).await?, 2);
    assert_eq!(registry.next_message_seq(second).await?, 1);
    registry.finalize(first, first_req, "detach").await?;
    assert!(matches!(
        registry.next_message_seq(first).await,
        Err(Error::StaleAttachment)
    ));
    Ok(())
}

/// The terminals each observer call named, in order.
fn recording_observer() -> (FocusObserver, Arc<StdMutex<Vec<Uuid>>>) {
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let observer: FocusObserver = Arc::new({
        let seen = Arc::clone(&seen);
        move |terminal| -> BoxFuture<'static, ()> {
            seen.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(terminal);
            Box::pin(async {})
        }
    });
    (observer, seen)
}

fn seen(calls: &StdMutex<Vec<Uuid>>) -> Vec<Uuid> {
    calls.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// Python's `_notify_focus` (terminals/leases.py:476-483): the observer hears a terminal once its
/// last focused attachment unfocuses, never while another attachment keeps focus, and never for
/// a stale attachment.
#[tokio::test]
async fn focus_loss_tells_the_observer_once_the_last_viewer_unfocuses() -> anyhow::Result<()> {
    let (registry, _events) = Registry::new(32);
    let mut changes = registry.subscribe_focus();
    let (observer, calls) = recording_observer();
    registry.set_focus_observer(observer);
    let terminal = Uuid::new_v4();
    let (web_req, gclient_req) = (requester(), requester());
    let web = registry
        .attach(terminal, web_req, Viewer::Web, Backend::Native)
        .await?;
    let gclient = registry
        .attach(terminal, gclient_req, Viewer::Gclient, Backend::Native)
        .await?;
    registry.set_focus(web, web_req, true).await?;
    registry.set_focus(gclient, gclient_req, true).await?;
    let gained = changes.try_recv()?;
    assert!(gained.focused);
    assert_eq!(gained.terminal_id, terminal);
    let snapshot = registry.focus_snapshot().await;
    assert_eq!(snapshot.sequence, gained.sequence);
    assert_eq!(snapshot.terminals, [terminal]);

    registry.set_focus(web, web_req, false).await?;
    assert!(seen(&calls).is_empty(), "gclient still holds focus");
    assert!(matches!(
        registry.set_focus(gclient, web_req, false).await,
        Err(Error::StaleAttachment)
    ));
    assert!(
        seen(&calls).is_empty(),
        "a stale attachment changes nothing"
    );
    assert!(matches!(
        changes.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));

    registry.set_focus(gclient, gclient_req, false).await?;
    assert_eq!(seen(&calls), [terminal]);
    let lost = changes.try_recv()?;
    assert!(!lost.focused);
    assert_eq!(lost.terminal_id, terminal);
    assert_eq!(lost.sequence, gained.sequence + 1);
    assert!(registry.focus_snapshot().await.terminals.is_empty());
    Ok(())
}

/// The observer is awaited after the registry lets go of the terminal: one that takes the
/// terminal's lock and reads focus again finishes instead of deadlocking.
#[tokio::test]
async fn the_focus_observer_runs_with_no_registry_lock_held() -> anyhow::Result<()> {
    let (registry, _events) = Registry::new(32);
    let registry = Arc::new(registry);
    let (reentered, mut heard) = tokio::sync::mpsc::unbounded_channel();
    let observer: FocusObserver = Arc::new({
        let registry = Arc::downgrade(&registry);
        move |terminal| -> BoxFuture<'static, ()> {
            let registry = registry.clone();
            let reentered = reentered.clone();
            Box::pin(async move {
                let Some(registry) = registry.upgrade() else {
                    return;
                };
                let _terminal = registry.lock(terminal).await;
                let _ = reentered.send(registry.focus_held(terminal).await);
            })
        }
    });
    registry.set_focus_observer(observer);
    let terminal = Uuid::new_v4();
    let web_req = requester();
    let web = registry
        .attach(terminal, web_req, Viewer::Web, Backend::Native)
        .await?;
    registry.set_focus(web, web_req, true).await?;

    let unfocus = tokio::time::timeout(
        Duration::from_secs(5),
        registry.set_focus(web, web_req, false),
    )
    .await;
    assert!(unfocus.is_ok(), "the observer deadlocked on a held lock");
    unfocus??;
    assert_eq!(
        heard.try_recv().ok(),
        Some(false),
        "the observer re-entered"
    );
    Ok(())
}

/// Gaining focus, or repeating an unfocused report, tells the observer nothing.
#[tokio::test]
async fn focus_gained_or_unchanged_never_tells_the_observer() -> anyhow::Result<()> {
    let (registry, _events) = Registry::new(32);
    let (observer, calls) = recording_observer();
    registry.set_focus_observer(observer);
    let terminal = Uuid::new_v4();
    let web_req = requester();
    let web = registry
        .attach(terminal, web_req, Viewer::Web, Backend::Native)
        .await?;
    registry.set_focus(web, web_req, false).await?;
    registry.set_focus(web, web_req, true).await?;
    registry.set_focus(web, web_req, true).await?;
    assert!(seen(&calls).is_empty());
    Ok(())
}

/// Python's `take_control` (terminals/leases.py:512): a takeover that unfocuses the displaced
/// holder tells the observer once no attachment keeps focus.
#[tokio::test]
async fn a_takeover_that_unfocuses_the_holder_tells_the_observer() -> anyhow::Result<()> {
    let (registry, _events) = Registry::new(32);
    let (observer, calls) = recording_observer();
    registry.set_focus_observer(observer);
    let terminal = Uuid::new_v4();
    let (first_req, second_req) = (requester(), requester());
    let first = registry
        .attach(terminal, first_req, Viewer::Web, Backend::Native)
        .await?;
    let second = registry
        .attach(terminal, second_req, Viewer::Web, Backend::Native)
        .await?;
    registry.take_control(first, first_req, false).await?;
    registry.set_focus(first, first_req, true).await?;

    let taken = registry.take_control(second, second_req, true).await?;
    assert_eq!(taken.displaced, Some(first.id));
    assert_eq!(seen(&calls), [terminal]);
    Ok(())
}

/// Python's `release_control` (terminals/leases.py:536): releasing a focused lease tells the
/// observer only when no other attachment keeps focus, and taking a free lease tells it
/// nothing.
#[tokio::test]
async fn releasing_a_focused_lease_tells_the_observer_once_no_focus_is_left() -> anyhow::Result<()>
{
    let (registry, _events) = Registry::new(32);
    let (observer, calls) = recording_observer();
    registry.set_focus_observer(observer);
    let terminal = Uuid::new_v4();
    let (first_req, second_req) = (requester(), requester());
    let first = registry
        .attach(terminal, first_req, Viewer::Web, Backend::Native)
        .await?;
    let second = registry
        .attach(terminal, second_req, Viewer::Web, Backend::Native)
        .await?;
    registry.take_control(first, first_req, false).await?;
    registry.set_focus(first, first_req, true).await?;
    registry.set_focus(second, second_req, true).await?;

    registry.release_control(first, first_req).await?;
    assert!(seen(&calls).is_empty(), "the second viewer keeps focus");
    registry.take_control(second, second_req, false).await?;
    assert!(seen(&calls).is_empty(), "a free lease displaces nobody");
    registry.release_control(second, second_req).await?;
    assert_eq!(seen(&calls), [terminal]);
    Ok(())
}

/// Python's `finalize` (terminals/leases.py:563): finalizing a focused viewer tells the observer
/// once no live attachment keeps focus. The observer runs after the registry lets go, so one
/// that takes the terminal's lock and reads focus again finishes.
#[tokio::test]
async fn finalizing_the_last_focused_viewer_tells_the_observer_with_no_lock_held()
-> anyhow::Result<()> {
    let (registry, _events) = Registry::new(32);
    let registry = Arc::new(registry);
    let (reentered, mut heard) = tokio::sync::mpsc::unbounded_channel();
    let observer: FocusObserver = Arc::new({
        let registry = Arc::downgrade(&registry);
        move |terminal| -> BoxFuture<'static, ()> {
            let registry = registry.clone();
            let reentered = reentered.clone();
            Box::pin(async move {
                let Some(registry) = registry.upgrade() else {
                    return;
                };
                let _terminal = registry.lock(terminal).await;
                let _ = reentered.send((terminal, registry.focus_held(terminal).await));
            })
        }
    });
    registry.set_focus_observer(observer);
    let terminal = Uuid::new_v4();
    let (web_req, gclient_req) = (requester(), requester());
    let web = registry
        .attach(terminal, web_req, Viewer::Web, Backend::Native)
        .await?;
    let gclient = registry
        .attach(terminal, gclient_req, Viewer::Gclient, Backend::Native)
        .await?;
    registry.set_focus(web, web_req, true).await?;
    registry.set_focus(gclient, gclient_req, true).await?;

    registry.finalize(web, web_req, "detach").await?;
    assert!(heard.try_recv().is_err(), "gclient still holds focus");
    let finalized = tokio::time::timeout(
        Duration::from_secs(5),
        registry.finalize(gclient, gclient_req, "detach"),
    )
    .await;
    assert!(finalized.is_ok(), "the observer deadlocked on a held lock");
    finalized??;
    assert_eq!(heard.try_recv().ok(), Some((terminal, false)));
    Ok(())
}
