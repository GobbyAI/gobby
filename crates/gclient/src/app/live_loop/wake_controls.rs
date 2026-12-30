//! Operator wake-policy actions through the live-loop outcome channel.

use tokio::sync::mpsc::UnboundedSender;
use uuid::Uuid;

use crate::app::{PaneId, Workspace};
use crate::daemon::{DaemonError, LiveDaemon};
use crate::ui::status::Toast;
use crate::ui::Chrome;

use super::jobs::{spawn_job, JobKey, JobOutcome, JobResult, JobTag};
use super::menu::{item_rects, menu_rect, ContextMenuState, MenuAction};

#[derive(Debug)]
pub enum WakeOutcome {
    Loaded {
        request: Uuid,
        terminal: Uuid,
        result: Result<Option<bool>, DaemonError>,
    },
    Set(Result<bool, DaemonError>),
    Reset(Result<u64, DaemonError>),
}

pub(super) fn load_open_menu(
    workspace: &Workspace<LiveDaemon>,
    chrome: &mut Chrome,
    outcomes: &UnboundedSender<JobOutcome>,
) {
    let Some(menu) = chrome.menu.as_mut() else {
        return;
    };
    let Some((index, pane)) = load_row(menu, None) else {
        return;
    };
    let Some(terminal) = bound_terminal(workspace, pane) else {
        remove_row(menu, index);
        return;
    };
    let request = Uuid::new_v4();
    menu.items[index].action = MenuAction::LoadPaneWakePolicy {
        pane,
        request: Some(request),
    };
    menu.items[index].enabled = false;
    let daemon = workspace.daemon().clone();
    spawn_job(outcomes, tag(&daemon), async move {
        JobResult::WakeControl(WakeOutcome::Loaded {
            request,
            terminal,
            result: daemon.pane_wake_policy(&terminal.to_string()).await,
        })
    });
}

pub(super) fn set(
    workspace: &Workspace<LiveDaemon>,
    outcomes: &UnboundedSender<JobOutcome>,
    pane: PaneId,
    terminal: Uuid,
    no_wakes: bool,
) {
    if bound_terminal(workspace, pane) != Some(terminal) {
        return;
    }
    let daemon = workspace.daemon().clone();
    spawn_job(outcomes, tag(&daemon), async move {
        JobResult::WakeControl(WakeOutcome::Set(
            daemon
                .set_pane_wake_policy(&terminal.to_string(), no_wakes)
                .await,
        ))
    });
}

pub(super) fn reset(workspace: &Workspace<LiveDaemon>, outcomes: &UnboundedSender<JobOutcome>) {
    let daemon = workspace.daemon().clone();
    spawn_job(outcomes, tag(&daemon), async move {
        JobResult::WakeControl(WakeOutcome::Reset(daemon.reset_pane_wakes().await))
    });
}

pub(super) fn apply(chrome: &mut Chrome, outcome: WakeOutcome) {
    let toast = match outcome {
        WakeOutcome::Loaded {
            request,
            terminal,
            result,
        } => {
            let Some(menu) = chrome.menu.as_mut() else {
                return;
            };
            let Some((index, pane)) = load_row(menu, Some(request)) else {
                return;
            };
            match result {
                Ok(Some(no_wakes)) => {
                    let item = &mut menu.items[index];
                    item.label = if no_wakes {
                        "No wakes (on)"
                    } else {
                        "No wakes"
                    }
                    .into();
                    item.action = MenuAction::SetPaneNoWakes {
                        pane,
                        terminal,
                        no_wakes: !no_wakes,
                    };
                    item.enabled = true;
                    refresh_rows(menu);
                    return;
                }
                Ok(None) => {
                    remove_row(menu, index);
                    return;
                }
                Err(error) => Toast::error(error.to_string()),
            }
        }
        WakeOutcome::Set(Ok(true)) => Toast::info("Wakes muted for this pane"),
        WakeOutcome::Set(Ok(false)) => Toast::info("Wakes enabled for this pane"),
        WakeOutcome::Reset(Ok(cleared)) => {
            Toast::info(format!("Pane wake settings cleared: {cleared}"))
        }
        WakeOutcome::Set(Err(error)) | WakeOutcome::Reset(Err(error)) => {
            Toast::error(error.to_string())
        }
    };
    chrome.notify(toast);
}

fn bound_terminal(workspace: &Workspace<LiveDaemon>, pane: PaneId) -> Option<Uuid> {
    Uuid::parse_str(&workspace.panes.get(&pane)?.terminal_id).ok()
}

fn tag(daemon: &LiveDaemon) -> JobTag {
    JobTag {
        id: 0,
        generation: daemon.generation(),
        key: JobKey::WakeControl,
    }
}

fn load_row(menu: &ContextMenuState, request: Option<Uuid>) -> Option<(usize, PaneId)> {
    menu.items
        .iter()
        .enumerate()
        .find_map(|(index, item)| match item.action {
            MenuAction::LoadPaneWakePolicy {
                pane,
                request: pending,
            } if pending == request => Some((index, pane)),
            _ => None,
        })
}

fn remove_row(menu: &mut ContextMenuState, index: usize) {
    menu.items.remove(index);
    if index < menu.selected {
        menu.selected -= 1;
    }
    menu.selected = menu.selected.min(menu.items.len().saturating_sub(1));
    refresh_rows(menu);
}

fn refresh_rows(menu: &mut ContextMenuState) {
    menu.item_rects = item_rects(menu_rect(menu.anchor, &menu.items), menu.items.len());
}
