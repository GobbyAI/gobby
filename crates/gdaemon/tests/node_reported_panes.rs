use std::{sync::Barrier, thread};

use gobby_daemon::{
    node_commands::{ComposerState, PaneComposer, ReportAgent, ReportPane},
    nodes::reported_panes::ReportedPaneStore,
};

fn pane(tail: &str) -> ReportPane {
    ReportPane {
        attention: None,
        injections: 2,
        composer: PaneComposer {
            state: ComposerState::Draft,
            line: Some("pending text".to_owned()),
        },
        idle: None,
        tail: tail.to_owned(),
    }
}

fn agent(terminal: &str, run: &str, pane: Option<ReportPane>) -> ReportAgent {
    ReportAgent {
        run_id: run.to_owned(),
        terminal_id: terminal.to_owned(),
        pid: 42,
        locator: "synthetic-locator".to_owned(),
        locator_key: "synthetic-key".to_owned(),
        workspace: None,
        pane,
        sandbox: None,
    }
}

#[test]
fn newer_revision_replaces_snapshot_and_returns_previous_panes() {
    let store = ReportedPaneStore::default();
    let first = agent("terminal-a", "run-a", Some(pane("first")));
    let next = agent("terminal-b", "run-b", None);
    assert!(
        store
            .apply_report("machine-a", 1, &[first])
            .is_some_and(|prior| prior.is_empty())
    );

    let earlier = store
        .apply_report("machine-a", 3, &[next])
        .expect("accepted revision");
    assert_eq!(earlier.len(), 1);
    assert_eq!(earlier["terminal-a"].pane, Some(pane("first")));
    assert!(store.get("terminal-a", "machine-a").is_none());
    let current = store.get("terminal-b", "machine-a").expect("new entry");
    assert_eq!(current.run_id, "run-b");
    assert!(current.pane.is_none());

    let stale = agent("terminal-c", "run-c", None);
    assert!(
        store
            .apply_report("machine-a", 2, std::slice::from_ref(&stale))
            .is_none()
    );
    assert!(store.apply_report("machine-a", 3, &[stale]).is_none());
    assert!(store.get("terminal-c", "machine-a").is_none());
    assert_eq!(store.get("terminal-b", "machine-a"), Some(current));
}

#[test]
fn reads_and_stops_are_scoped_to_the_hosting_machine() {
    let store = ReportedPaneStore::default();
    store.apply_report("machine-a", 4, &[agent("terminal", "run-a", None)]);
    store.apply_report("machine-b", 1, &[agent("terminal", "run-b", None)]);
    assert_eq!(
        store.get("terminal", "machine-a").map(|entry| entry.run_id),
        Some("run-a".to_owned())
    );
    assert!(store.get("terminal", "unseen-machine").is_none());

    store.mark_stopped("terminal", "machine-b");
    let a = store.get("terminal", "machine-a").expect("machine A entry");
    let b = store.get("terminal", "machine-b").expect("machine B entry");
    assert_eq!(
        (b.machine_id.as_str(), b.run_id.as_str()),
        ("machine-b", "run-b")
    );
    assert!(!a.stopped);
    assert!(b.stopped);
    store.mark_stopped("missing-terminal", "machine-b");
    assert!(store.get("missing-terminal", "machine-b").is_none());
}

#[test]
fn a_stop_carries_only_while_the_same_run_occupies_the_terminal() {
    let store = ReportedPaneStore::default();
    let same = agent("terminal", "run-a", None);
    store.apply_report("machine-a", 1, std::slice::from_ref(&same));
    store.mark_stopped("terminal", "machine-a");
    store.apply_report("machine-a", 2, &[same]);
    assert!(
        store
            .get("terminal", "machine-a")
            .is_some_and(|entry| entry.stopped)
    );

    store.apply_report("machine-a", 3, &[agent("terminal", "run-b", None)]);
    assert!(
        store
            .get("terminal", "machine-a")
            .is_some_and(|entry| !entry.stopped)
    );
    store.apply_report("machine-a", 4, &[]);
    assert!(store.get("terminal", "machine-a").is_none());
}

#[test]
fn pre_report_tails_are_visible_but_not_previous_report_entries() {
    let store = ReportedPaneStore::default();
    store.record_tail("terminal", "machine-a", "run-a", "captured".to_owned());
    assert!(store.get("terminal", "machine-a").is_some_and(|entry| {
        entry.pane.is_some_and(|pane| {
            pane.tail == "captured" && pane.composer.state == ComposerState::Unknown
        })
    }));
    store.mark_stopped("terminal", "machine-a");
    assert!(store.machine_ids().is_empty());

    let report = agent("terminal", "run-a", Some(pane("reported")));
    let previous = store
        .apply_report("machine-a", 1, &[report])
        .expect("first report");
    assert!(previous.is_empty());
    let current = store.get("terminal", "machine-a").expect("reported entry");
    assert!(!current.stopped);
    assert_eq!(current.pane, Some(pane("reported")));
}

#[test]
fn tail_update_preserves_same_run_state_and_resets_for_a_different_run() {
    let store = ReportedPaneStore::default();
    let report = agent("terminal", "run-a", Some(pane("reported")));
    store.apply_report("machine-a", 1, &[report]);
    store.mark_stopped("terminal", "machine-a");
    store.record_tail("terminal", "machine-a", "run-a", "captured".to_owned());
    assert!(
        store
            .get("terminal", "machine-a")
            .is_some_and(|entry| { entry.stopped && entry.pane == Some(pane("captured")) })
    );

    store.record_tail("terminal", "machine-a", "run-b", "new tail".to_owned());
    let replaced = store
        .get("terminal", "machine-a")
        .expect("replacement tail");
    assert_eq!(replaced.run_id, "run-b");
    assert!(!replaced.stopped);
    let pane = replaced.pane.expect("synthetic pane");
    assert_eq!(pane.tail, "new tail");
    assert_eq!(pane.injections, 0);
    assert_eq!(pane.composer.state, ComposerState::Unknown);
    assert!(pane.attention.is_none() && pane.composer.line.is_none() && pane.idle.is_none());
}

#[test]
fn machine_enumeration_omits_unreported_tails_and_keeps_insertion_order() {
    let store = ReportedPaneStore::default();
    store.record_tail("terminal", "machine-z", "run-z", String::new());
    store.record_tail("terminal", "machine-unreported", "run-x", String::new());
    assert!(store.machine_ids().is_empty());
    store.apply_report("machine-a", 1, &[]);
    assert_eq!(store.machine_ids(), ["machine-a"]);
    store.apply_report("machine-z", 1, &[]);
    assert_eq!(store.machine_ids(), ["machine-z", "machine-a"]);
}

#[test]
fn concurrent_reports_leave_only_the_highest_revision_snapshot() {
    let store = ReportedPaneStore::default();
    let ready = Barrier::new(2);
    thread::scope(|scope| {
        for (revision, terminal) in [(5, "older"), (6, "newer")] {
            let store = &store;
            let ready = &ready;
            scope.spawn(move || {
                ready.wait();
                store.apply_report("machine-a", revision, &[agent(terminal, "run", None)]);
            });
        }
    });
    assert!(store.get("newer", "machine-a").is_some());
    assert!(store.get("older", "machine-a").is_none());
}
