use std::time::Duration;

use gobby_agents::spawn_execute::{
    LaunchOutcome, LaunchSettlement, PLACEMENT_WAIT, PaneSettlement, PlacedLaunch, placement_wait,
    settle_placed_launch,
};

fn settle<'a>(
    outcome: LaunchOutcome,
    bound_terminal: Option<&'a str>,
    bind_error: Option<&'a str>,
) -> LaunchSettlement<'a> {
    settle_placed_launch(&PlacedLaunch {
        outcome,
        bound_terminal,
        bind_error,
    })
}

#[test]
fn wait_without_a_spawn_timeout_is_the_placement_default() {
    assert_eq!(placement_wait(None), Duration::from_secs(30));
}

#[test]
fn wait_is_the_shorter_of_the_spawn_timeout_and_the_default() {
    assert_eq!(
        (
            placement_wait(Some(Duration::from_secs(10))),
            placement_wait(Some(Duration::from_secs(60))),
        ),
        (Duration::from_secs(10), PLACEMENT_WAIT)
    );
}

#[test]
fn launched_settles_the_pane() {
    assert_eq!(
        settle(LaunchOutcome::Launched, Some("terminal-1"), None),
        LaunchSettlement {
            pane: PaneSettlement::Settle,
            compensate_attempt: false,
            placement_error: None,
        }
    );
}

#[test]
fn failed_launch_releases_the_bound_terminal_and_compensates() {
    assert_eq!(
        settle(LaunchOutcome::Failed, Some("terminal-1"), None),
        LaunchSettlement {
            pane: PaneSettlement::Release {
                terminal: Some("terminal-1"),
            },
            compensate_attempt: true,
            placement_error: None,
        }
    );
}

#[test]
fn failed_bind_reports_its_placement_error() {
    assert_eq!(
        settle(LaunchOutcome::Failed, Some("terminal-1"), Some("forbidden")),
        LaunchSettlement {
            pane: PaneSettlement::Release {
                terminal: Some("terminal-1"),
            },
            compensate_attempt: true,
            placement_error: Some("forbidden"),
        }
    );
}

// Another pane holds the terminal, so the release names none.
#[test]
fn busy_bind_releases_no_terminal() {
    assert_eq!(
        settle(LaunchOutcome::Failed, Some("terminal-1"), Some("busy")),
        LaunchSettlement {
            pane: PaneSettlement::Release { terminal: None },
            compensate_attempt: true,
            placement_error: Some("busy"),
        }
    );
}

#[test]
fn undispatched_launch_releases_and_compensates() {
    assert_eq!(
        settle(LaunchOutcome::NotDispatched, None, None),
        LaunchSettlement {
            pane: PaneSettlement::Release { terminal: None },
            compensate_attempt: true,
            placement_error: None,
        }
    );
}

#[test]
fn launch_in_doubt_holds_the_pane_without_compensation() {
    assert_eq!(
        settle(LaunchOutcome::InDoubt, Some("terminal-1"), None),
        LaunchSettlement {
            pane: PaneSettlement::Hold,
            compensate_attempt: false,
            placement_error: None,
        }
    );
}
