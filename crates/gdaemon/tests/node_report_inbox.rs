use gobby_daemon::node_commands::{CONTRACT_VERSION, ExitReason, ReportBody, ReportExit};
use gobby_daemon::nodes::report_inbox::{NodeReportInbox, SubmitError};
use std::cell::RefCell;
use tokio::sync::oneshot;

fn report(epoch: Option<u64>, revision: u64) -> ReportBody {
    ReportBody {
        v: CONTRACT_VERSION,
        hub_epoch: epoch,
        revision,
        host_epoch: 1,
        accepted: vec![],
        agents: vec![],
        exits: vec![],
    }
}

fn exit(terminal: &str, code: i64) -> ReportExit {
    ReportExit {
        run_id: "example-run".to_owned(),
        terminal_id: terminal.to_owned(),
        launched: true,
        exit_code: Some(code),
        reason: ExitReason::Exited,
        workspace: None,
        sandbox: None,
    }
}

fn size(body: &ReportBody) -> usize {
    serde_json::to_vec(body).unwrap().len()
}

async fn no_effect(_: &str, _: &ReportBody) -> Result<(), &'static str> {
    Ok(())
}

#[tokio::test]
async fn epoch_and_high_water_are_checked_before_effects() {
    let inbox = NodeReportInbox::new();
    let epoch = inbox.hub_epoch();
    let effects = RefCell::new(Vec::new());
    let record = async |machine: &str, body: &ReportBody| {
        effects
            .borrow_mut()
            .push((machine.to_owned(), body.revision));
        Ok(())
    };

    assert_eq!(
        inbox
            .submit("a", report(None, 1), usize::MAX, record, no_effect)
            .await,
        Err(SubmitError::Stale { hub_epoch: epoch })
    );
    assert_eq!(
        inbox
            .submit(
                "a",
                report(Some(epoch ^ 1), 1),
                usize::MAX,
                record,
                no_effect
            )
            .await,
        Err(SubmitError::Stale { hub_epoch: epoch })
    );
    inbox
        .submit("a", report(Some(epoch), 2), usize::MAX, record, no_effect)
        .await
        .unwrap();
    assert_eq!(
        inbox
            .submit("a", report(Some(epoch), 2), usize::MAX, record, no_effect)
            .await,
        Err(SubmitError::Stale { hub_epoch: epoch })
    );
    inbox
        .submit("b", report(Some(epoch), 1), usize::MAX, record, no_effect)
        .await
        .unwrap();
    assert_eq!(
        *effects.borrow(),
        [(String::from("a"), 2), (String::from("b"), 1)]
    );
}

#[tokio::test]
async fn backlog_counts_held_bytes_and_drain_preserves_high_water() {
    let inbox = NodeReportInbox::new();
    let epoch = Some(inbox.hub_epoch());
    let first = report(epoch, 1);
    let budget = size(&first);
    inbox
        .submit("a", first, budget, no_effect, no_effect)
        .await
        .unwrap();
    assert_eq!(
        inbox
            .submit("a", report(epoch, 2), budget, no_effect, no_effect)
            .await,
        Err(SubmitError::BacklogFull)
    );
    inbox
        .submit("b", report(epoch, 1), budget, no_effect, no_effect)
        .await
        .unwrap();
    let drained = inbox.take();
    assert_eq!(
        drained
            .iter()
            .map(|(machine, _)| machine.as_str())
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
    assert!(inbox.take().is_empty());
    assert_eq!(
        inbox
            .submit("a", report(epoch, 1), budget, no_effect, no_effect)
            .await,
        Err(SubmitError::Stale {
            hub_epoch: inbox.hub_epoch()
        })
    );
    inbox
        .submit("a", report(epoch, 2), budget, no_effect, no_effect)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_pending_reservation_counts_and_cancellation_releases_it() {
    let inbox = NodeReportInbox::new();
    let epoch = Some(inbox.hub_epoch());
    let first = report(epoch, 1);
    let budget = size(&first);
    let (entered, ready) = oneshot::channel();
    let mut pending = Box::pin(inbox.submit(
        "a",
        first,
        budget,
        async |_, _| {
            entered.send(()).unwrap();
            std::future::pending().await
        },
        no_effect,
    ));
    let entered = tokio::select! {
        _ = &mut pending => false,
        result = ready => result.is_ok(),
    };
    assert!(entered, "workspace effect did not start");
    assert_eq!(
        inbox
            .submit("a", report(epoch, 2), budget, no_effect, no_effect)
            .await,
        Err(SubmitError::BacklogFull)
    );
    drop(pending);
    assert!(inbox.take().is_empty());
    inbox
        .submit("a", report(epoch, 2), budget, no_effect, no_effect)
        .await
        .unwrap();
}

#[tokio::test]
async fn effects_run_in_order_and_failures_leave_no_snapshot() {
    let inbox = NodeReportInbox::new();
    let epoch = Some(inbox.hub_epoch());
    let body = report(epoch, 1);
    let budget = size(&body);
    let order = RefCell::new(Vec::new());

    assert_eq!(
        inbox
            .submit(
                "a",
                body,
                budget,
                async |_, _| Err("workspace"),
                async |_, _| { panic!("sandbox ran after workspace failure") }
            )
            .await,
        Err(SubmitError::Workspace("workspace"))
    );
    assert_eq!(
        inbox
            .submit(
                "a",
                report(epoch, 2),
                budget,
                async |machine, body| {
                    assert_eq!((machine, body.revision), ("a", 2));
                    order.borrow_mut().push("workspace");
                    Ok(())
                },
                async |machine, body| {
                    assert_eq!((machine, body.revision), ("a", 2));
                    order.borrow_mut().push("sandbox");
                    Err("sandbox")
                }
            )
            .await,
        Err(SubmitError::Sandbox("sandbox"))
    );
    assert_eq!(*order.borrow(), ["workspace", "sandbox"]);
    assert!(inbox.take().is_empty());
    assert_eq!(
        inbox
            .submit("a", report(epoch, 2), budget, no_effect, no_effect)
            .await,
        Err(SubmitError::Stale {
            hub_epoch: inbox.hub_epoch()
        })
    );
    inbox
        .submit("a", report(epoch, 3), budget, no_effect, no_effect)
        .await
        .unwrap();
}

#[tokio::test]
async fn late_report_contributes_ordered_exits_without_replacing_snapshot() {
    let inbox = NodeReportInbox::new();
    let epoch = Some(inbox.hub_epoch());
    let mut first = report(epoch, 1);
    first.exits = vec![exit("second", 3), exit("third", 4), exit("third", 5)];
    let (entered, ready) = oneshot::channel();
    let (unblock, resume) = oneshot::channel();
    let older = inbox.submit(
        "a",
        first,
        usize::MAX,
        async |_, _| {
            entered.send(()).unwrap();
            resume.await.unwrap();
            Ok(())
        },
        no_effect,
    );
    let newer = async {
        if ready.await.is_err() {
            return Ok(());
        }
        let mut second = report(epoch, 2);
        second.exits = vec![exit("first", 1), exit("second", 2)];
        let outcome = inbox
            .submit("a", second, usize::MAX, no_effect, no_effect)
            .await;
        let _ = unblock.send(());
        outcome
    };
    let (older, newer) = tokio::join!(older, newer);
    older.unwrap();
    newer.unwrap();

    let mut drained = inbox.take();
    assert_eq!(drained.len(), 1);
    let (_, taken) = drained.pop().unwrap();
    assert_eq!(taken.snapshot, report(epoch, 2));
    assert_eq!(
        taken.exits,
        [exit("first", 1), exit("second", 3), exit("third", 5)]
    );
}
