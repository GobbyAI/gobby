//! The search for the one pane whose screen shows a code.
//!
//! Every live pane counts, whatever runs in it. One pass that finds the code is not enough: the
//! next whole pass must find exactly that pane again. A pane that is listed and cannot be read
//! spoils its pass, because it may be a second one.

use std::fmt;
use std::sync::Mutex;
use std::time::Duration;

use futures_util::future::join_all;
use gobby_terminals::control::ControlError;
use serde_json::Value;
use tokio::time::{Instant, sleep_until, timeout_at};

use super::{LinkRefusal, WindowLimits, locked};
use crate::run_terminal::{RunHost, RunHostControl};

/// The rest between two passes, so a line that is still being drawn is not read in a tight loop.
const PASS_GAP: Duration = Duration::from_millis(50);
const SCREEN_MAX_BYTES: usize = 262_144;

const TIMED_OUT: &str = "timed out";

/// One live pane of this machine's terminal host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostPane {
    pub host_terminal_id: String,
    pub host_epoch: String,
}

/// The text of one pane, held only until it was compared with a code.
pub struct ScreenText(String);

impl ScreenText {
    pub fn new(text: String) -> Self {
        Self(text)
    }

    /// Whether the whole of `code` stands on the screen, wrapped lines included.
    pub fn shows(&self, code: &str) -> bool {
        let text: String = self.0.split_whitespace().collect();
        text.contains(code)
    }
}

impl fmt::Debug for ScreenText {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ScreenText")
    }
}

/// A pane that could not be read, and the kind of error.
type Unread = (String, &'static str);

/// What one whole pass over the listed panes found.
struct Pass {
    shows: Vec<HostPane>,
    unread: Vec<Unread>,
}

/// The one pane that shows `code` in two whole passes in a row, within the search time.
pub(super) async fn find(
    host: &dyn RunHost,
    code: &str,
    limits: &WindowLimits,
) -> Result<HostPane, LinkRefusal> {
    let deadline = Instant::now() + limits.search;
    let mut found: Option<HostPane> = None;
    let mut unread;
    loop {
        let started = Instant::now();
        match pass(host, code, limits, deadline).await {
            Ok(mut pass) => {
                if pass.shows.len() > 1 {
                    return Err(LinkRefusal::TwoPanes);
                }
                unread = pass.unread;
                let shown = pass.shows.pop().filter(|_| unread.is_empty());
                if let Some(shown) = &shown
                    && found.as_ref() == Some(shown)
                {
                    return Ok(shown.clone());
                }
                found = shown;
            }
            Err(kind) => {
                tracing::debug!(kind, "The terminal host's panes cannot be listed");
                (found, unread) = (None, vec![(String::from("every pane"), kind)]);
            }
        }
        // A pass that cannot end in time would only make readable panes look unreadable.
        let next = Instant::now() + PASS_GAP;
        if next + started.elapsed() >= deadline {
            break;
        }
        sleep_until(next).await;
    }
    if unread.is_empty() {
        return Err(LinkRefusal::NoPane);
    }
    for (pane, kind) in unread {
        tracing::warn!(
            pane,
            kind,
            "A Codex window stays unlinked: a pane cannot be read"
        );
    }
    Err(LinkRefusal::Unreadable)
}

/// Reads every listed pane once, `panes_at_once` at a time, one connection each.
async fn pass(
    host: &dyn RunHost,
    code: &str,
    limits: &WindowLimits,
    deadline: Instant,
) -> Result<Pass, &'static str> {
    let mut control = open(host, deadline).await?;
    let panes = list(control.as_mut(), deadline).await?;
    let readers = limits.panes_at_once.min(panes.len());
    let waiting = Mutex::new(panes.into_iter());
    let mut first = Some(control);
    let read = join_all((0..readers).map(|_| {
        let mut control = first.take();
        let waiting = &waiting;
        async move {
            let mut pass = Pass {
                shows: Vec::new(),
                unread: Vec::new(),
            };
            loop {
                let Some(pane) = locked(waiting).next() else {
                    return pass;
                };
                match screen(host, &mut control, &pane, limits, deadline).await {
                    Ok(screen) if screen.shows(code) => pass.shows.push(pane),
                    Ok(_) => {}
                    Err(kind) => pass.unread.push((pane.host_terminal_id, kind)),
                }
            }
        }
    }))
    .await;
    let mut pass = Pass {
        shows: Vec::new(),
        unread: Vec::new(),
    };
    for part in read {
        pass.shows.extend(part.shows);
        pass.unread.extend(part.unread);
    }
    // A pane that closed meanwhile hides nothing.
    if !pass.unread.is_empty()
        && let Ok(mut control) = open(host, deadline).await
        && let Ok(listed) = list(control.as_mut(), deadline).await
    {
        pass.unread
            .retain(|(id, _)| listed.iter().any(|pane| pane.host_terminal_id == *id));
    }
    Ok(pass)
}

/// One pane's text. A connection that failed is not used again.
async fn screen(
    host: &dyn RunHost,
    control: &mut Option<Box<dyn RunHostControl>>,
    pane: &HostPane,
    limits: &WindowLimits,
    deadline: Instant,
) -> Result<ScreenText, &'static str> {
    let mut open_control = match control.take() {
        Some(control) => control,
        None => open(host, deadline).await?,
    };
    let snapshot = open_control.snapshot(
        &pane.host_terminal_id,
        "text",
        SCREEN_MAX_BYTES,
        limits.screen_lines,
    );
    let snapshot = timeout_at(deadline, snapshot)
        .await
        .map_err(|_| TIMED_OUT)?
        .map_err(|error| kind(&error))?;
    *control = Some(open_control);
    Ok(ScreenText::new(snapshot.text))
}

async fn open(
    host: &dyn RunHost,
    deadline: Instant,
) -> Result<Box<dyn RunHostControl>, &'static str> {
    timeout_at(deadline, host.open())
        .await
        .map_err(|_| TIMED_OUT)?
        .map_err(|error| kind(&error))
}

async fn list(
    control: &mut dyn RunHostControl,
    deadline: Instant,
) -> Result<Vec<HostPane>, &'static str> {
    let inventory = timeout_at(deadline, control.list())
        .await
        .map_err(|_| TIMED_OUT)?
        .map_err(|error| kind(&error))?;
    inventory
        .terminals
        .iter()
        .map(|terminal| {
            Some(HostPane {
                host_terminal_id: terminal
                    .get("host_terminal_id")
                    .and_then(Value::as_str)?
                    .into(),
                host_epoch: inventory.epoch.clone(),
            })
        })
        .collect::<Option<_>>()
        .ok_or("listed a pane without an id")
}

/// The kind of an error. Its own text may quote the host, so it is never logged.
fn kind(error: &ControlError) -> &'static str {
    match error {
        ControlError::Host { .. } => "the host refused",
        ControlError::Io(_) | ControlError::NotSent(_) | ControlError::Closed => {
            "the connection failed"
        }
        _ => "the reply was unusable",
    }
}
