use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::daemon::{Answer, AnswerRefusal, Daemon, DaemonError, LiveDaemon, RosterEntry};
use crate::frame_source::FrameError;
use crate::ui::dialogs::Dialog;
use crate::ui::status::Toast;
use crate::ui::text::truncate_end;
use crate::ui::{Chrome, Mode};

use super::Workspace;

impl<D: Daemon> Workspace<D> {
    /// Surface each provider failure once while its roster item remains current.
    /// Provider failures stay outside the needs-you classifier and response flow.
    pub(super) fn present_roster_warnings(&mut self, chrome: &mut Chrome) {
        let mut current = std::collections::HashSet::new();
        for entry in &self.attention.entries {
            let Some(attention) = &entry.attention else {
                continue;
            };
            if attention.kind.as_deref() != Some("non_actionable")
                || attention.reason.as_deref() != Some("provider_error")
            {
                continue;
            }
            let key = (
                entry.entry_id.clone(),
                attention.attention_id.clone(),
                attention.fingerprint.clone(),
            );
            if !self.attention.warned.contains(&key) {
                if let Some(toast) = blocked_attention_toast(entry) {
                    chrome.notify(toast);
                }
            }
            current.insert(key);
        }
        self.attention.warned = current;
    }
}

#[derive(Clone, Debug)]
pub struct PendingAttention {
    entry_id: String,
    attention_id: String,
    fingerprint: String,
    option_values: Vec<u64>,
}

/// An answer the person submitted, waiting to be sent.
#[derive(Debug)]
pub(super) struct ResponseSubmission {
    pending: PendingAttention,
    answer: Answer,
}

/// What the outcome of a sent answer needs to land.
#[derive(Debug)]
pub struct Answered {
    /// The prompt that was answered.
    pending: PendingAttention,
    result: Result<(), DaemonError>,
    /// After a changed prompt, the entry's new one, when the roster has it.
    current: Option<Prompt>,
}

#[derive(Debug)]
struct Prompt {
    pending: PendingAttention,
    prompt: String,
    options: Vec<String>,
}

/// Open the response dialog for the first actionable prompt among the known
/// attention entries, or for `entry_id` alone when its row was clicked.
pub(super) async fn open_response_dialog<D: Daemon>(
    workspace: &mut Workspace<D>,
    chrome: &mut Chrome,
    entry_id: Option<&str>,
) -> Result<(), DaemonError> {
    let known_entries = workspace.attention_entry_ids();
    let entries = workspace
        .daemon
        .roster()
        .await?
        .into_iter()
        .filter(|entry| known_entries.iter().any(|known| known == &entry.entry_id))
        .filter(|entry| entry_id.is_none_or(|wanted| wanted == entry.entry_id))
        .collect::<Vec<_>>();
    present_attention(chrome, &mut workspace.pending_attention, &entries);
    Ok(())
}

fn present_attention(
    chrome: &mut Chrome,
    pending_attention: &mut Option<PendingAttention>,
    entries: &[RosterEntry],
) {
    let prompt = entries.iter().cloned().find_map(parse_prompt);
    let Some(prompt) = prompt else {
        let toast = entries
            .iter()
            .find_map(blocked_attention_toast)
            .unwrap_or_else(|| Toast::warning("No actionable attention prompt."));
        chrome.notify(toast);
        return;
    };
    present_prompt(chrome, pending_attention, prompt, Some(0));
}

fn present_prompt(
    chrome: &mut Chrome,
    pending_attention: &mut Option<PendingAttention>,
    prompt: Prompt,
    selected: Option<usize>,
) {
    chrome.dialog = Some(Dialog::Respond {
        entry_id: prompt.pending.entry_id.clone(),
        prompt: prompt.prompt,
        options: prompt.options,
        selected,
        text: String::new(),
    });
    chrome.mode = Mode::Respond;
    *pending_attention = Some(prompt.pending);
}

fn blocked_attention_toast(entry: &RosterEntry) -> Option<Toast> {
    let attention = entry.attention.as_ref()?;
    if attention.kind.as_deref() != Some("non_actionable")
        && !(attention.kind.as_deref() == Some("actionable")
            && attention.reason.as_deref() == Some("composer_blocked"))
    {
        return None;
    }
    let raw_message = attention
        .payload
        .as_ref()
        .and_then(|payload| payload.get("message"))
        .and_then(serde_json::Value::as_str);
    let printable = raw_message
        .unwrap_or_default()
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>();
    let message = printable.split_whitespace().collect::<Vec<_>>().join(" ");
    let (title, body) = if message.is_empty() {
        ("Agent blocked", "No details were provided.".to_string())
    } else if attention.reason.as_deref() == Some("provider_error") {
        ("Provider error", truncate_end(&message, 80))
    } else if attention.reason.as_deref() == Some("composer_blocked") {
        ("Composer blocked", message)
    } else {
        ("Agent blocked", truncate_end(&message, 80))
    };
    Some(Toast::warning(title).with_body(body))
}

/// Route a key to the open response dialog. Enter yields the answer to send;
/// the loop sends it as a job, so a slow daemon never holds up a frame.
pub(super) fn route_response_input(
    workspace: &mut Workspace<LiveDaemon>,
    chrome: &mut Chrome,
    key: &KeyEvent,
) -> Option<ResponseSubmission> {
    if !matches!(chrome.dialog, Some(Dialog::Respond { .. })) {
        chrome.mode = Mode::Terminal;
        workspace.pending_attention = None;
        return None;
    }

    match key.code {
        KeyCode::Esc => {
            chrome.dialog = None;
            chrome.mode = Mode::Terminal;
            workspace.pending_attention = None;
        }
        KeyCode::Up => adjust_selection(chrome, -1),
        KeyCode::Down => adjust_selection(chrome, 1),
        KeyCode::Backspace => {
            if let Some(Dialog::Respond { text, .. }) = &mut chrome.dialog {
                text.pop();
            }
        }
        KeyCode::Char(character)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            if let Some(Dialog::Respond { options, text, .. }) = &mut chrome.dialog {
                if options.is_empty() {
                    text.push(character);
                }
            }
        }
        KeyCode::Enter => return submit_response(workspace, chrome),
        _ => {}
    }
    None
}

fn adjust_selection(chrome: &mut Chrome, delta: isize) {
    let Some(Dialog::Respond {
        options, selected, ..
    }) = &mut chrome.dialog
    else {
        return;
    };
    let Some(last) = options.len().checked_sub(1) else {
        return;
    };
    *selected = Some(match *selected {
        Some(index) if delta < 0 => index.saturating_sub(1),
        Some(index) => (index + 1).min(last),
        None if delta < 0 => last,
        None => 0,
    });
}

/// Take the pending prompt before the answer is sent, so it is answered once
/// however many times Enter is pressed while the daemon is slow to reply. The
/// dialog stays open until the outcome lands.
fn submit_response(
    workspace: &mut Workspace<LiveDaemon>,
    chrome: &mut Chrome,
) -> Option<ResponseSubmission> {
    let pending = workspace.pending_attention.as_ref()?;
    let Some(Dialog::Respond { selected, text, .. }) = &chrome.dialog else {
        return None;
    };
    let option = selected.and_then(|index| pending.option_values.get(index));
    let answer = if let Some(option) = option {
        Answer::option(&pending.fingerprint, *option)
    } else if !text.is_empty() {
        Answer::text(&pending.fingerprint, text)
    } else {
        return None;
    };
    let pending = workspace.pending_attention.take()?;
    Some(ResponseSubmission { pending, answer })
}

impl ResponseSubmission {
    /// Send the answer once; the prompt comes back with the outcome. When the
    /// prompt changed, read the roster for the one the entry shows now.
    pub(super) async fn send(self, daemon: LiveDaemon) -> Answered {
        let pending = self.pending;
        let result = daemon
            .respond(&pending.entry_id, &pending.attention_id, &self.answer)
            .await;
        let mut current = None;
        if matches!(result, Err(PROMPT_CHANGED)) {
            let roster = daemon.roster().await.unwrap_or_default();
            current = roster
                .into_iter()
                .find(|entry| entry.entry_id == pending.entry_id)
                .and_then(parse_prompt)
                .filter(|prompt| !prompt.pending.asks_the_same(&pending));
        }
        Answered {
            pending,
            result,
            current,
        }
    }
}

const PROMPT_CHANGED: DaemonError = DaemonError::AnswerRefused(AnswerRefusal::PromptChanged);

impl PendingAttention {
    fn asks_the_same(&self, other: &Self) -> bool {
        self.attention_id == other.attention_id && self.fingerprint == other.fingerprint
    }
}

/// Land a sent answer. Success closes the dialog it came from. A changed
/// prompt replaces that dialog with the new prompt, or closes it when none is
/// known. Any other refusal leaves the dialog open with its prompt answerable
/// again. A refusal says why.
pub(super) fn apply_response(
    workspace: &mut Workspace<LiveDaemon>,
    chrome: &mut Chrome,
    answered: Answered,
) {
    let Answered {
        pending,
        result,
        current,
    } = answered;
    let dialog_open = matches!(chrome.dialog, Some(Dialog::Respond { .. }))
        && workspace.pending_attention.is_none();
    match result {
        Ok(()) => {
            if dialog_open {
                chrome.dialog = None;
                chrome.mode = Mode::Terminal;
            }
            chrome.notify(Toast::success("Response sent."));
        }
        Err(error) => {
            if dialog_open && error == PROMPT_CHANGED {
                chrome.dialog = None;
                chrome.mode = Mode::Terminal;
                if let Some(prompt) = current {
                    // Nobody has read this prompt yet, so a second Enter meant
                    // for the old one must not answer it.
                    present_prompt(chrome, &mut workspace.pending_attention, prompt, None);
                }
            } else if dialog_open {
                workspace.pending_attention = Some(pending);
            }
            chrome.notify(Toast::error(FrameError::from(error).to_string()));
        }
    }
}

fn parse_prompt(entry: RosterEntry) -> Option<Prompt> {
    let attention = entry.attention?;
    if attention.reason.as_deref() == Some("composer_blocked") {
        return None;
    }
    if attention
        .kind
        .as_deref()
        .is_some_and(|kind| kind != "actionable")
    {
        return None;
    }
    let attention_id = attention.attention_id?;
    let fingerprint = attention.fingerprint?;
    let payload = attention.payload?;
    let prompt = payload
        .get("prompt")
        .or_else(|| payload.get("question"))
        .or_else(|| payload.get("excerpt"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("Attention requires a response")
        .to_string();

    let mut labels = Vec::new();
    let mut values = Vec::new();
    for (index, option) in payload
        .get("options")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
    {
        let value = option
            .get("option")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(index as u64 + 1);
        let label = option
            .get("label")
            .and_then(serde_json::Value::as_str)
            .or_else(|| option.as_str())
            .unwrap_or("Option")
            .to_string();
        values.push(value);
        labels.push(label);
    }

    Some(Prompt {
        pending: PendingAttention {
            entry_id: entry.entry_id,
            attention_id,
            fingerprint,
            option_values: values,
        },
        prompt,
        options: labels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Attention;
    use serde_json::json;

    fn blocked_entry(reason: &str, payload: serde_json::Value) -> RosterEntry {
        RosterEntry {
            entry_id: "run:provider-error".to_string(),
            attention: Some(Attention {
                kind: Some("non_actionable".to_string()),
                reason: Some(reason.to_string()),
                payload: Some(payload),
                ..Attention::default()
            }),
            ..RosterEntry::default()
        }
    }

    #[tokio::test]
    async fn composer_blocked_shows_release_guidance_from_roster() {
        for (block, cause) in [
            ("gap", "a terminal host event gap"),
            ("interrupt", "an interrupt"),
        ] {
            let session_ref = "gobby#16035";
            let message = format!(
                "Check pane has no draft; run release_composer(session_id=\"{session_ref}\"). \
             A wake is withheld after {cause} left its composer unconfirmed."
            );
            let mut workspace = Workspace::scripted();
            workspace.daemon_mut().set_roster(json!({
            "epoch": "attention-1", "seq": 1,
            "entries": [{
                "entry_id": "session:composer", "session_id": "composer",
                "lifecycle_status": "paused",
                "attention": {
                    "attention_id": "att-composer", "fingerprint": format!("composer_blocked:{block}"),
                    "kind": "actionable", "reason": "composer_blocked",
                    "payload": {"message": message}
                }
            }]
        }));
            workspace
                .reconcile_subscribe_first()
                .expect("composer roster");
            assert_eq!(workspace.attention_entry_ids(), ["session:composer"]);
            let mut chrome = Chrome::dark();
            open_response_dialog(&mut workspace, &mut chrome, Some("session:composer"))
                .await
                .expect("composer details");
            assert!(chrome.dialog.is_none());
            assert!(workspace.pending_attention.is_none());
            let toast = chrome.alert_log.last().expect("composer warning");
            assert_eq!(toast.title, "Composer blocked");
            let body = toast.body.as_deref().expect("release guidance");
            assert_eq!(body, message);
            assert!(body.contains(&format!("release_composer(session_id=\"{session_ref}\")")));
            let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 6))
                .expect("toast terminal");
            terminal
                .draw(|frame| {
                    crate::ui::status::render_toast_notification(frame, frame.area(), &chrome);
                })
                .expect("render composer toast");
            let screen: String = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            assert!(screen.contains(&format!("release_composer(session_id=\"{session_ref}\")")));
        }
    }

    #[test]
    fn missing_provider_message_has_safe_blocked_fallback() {
        for payload in [json!({}), json!({"message": 500})] {
            let mut workspace = Workspace::scripted();
            workspace.attention.entries = vec![blocked_entry("provider_error", payload)];
            let mut chrome = Chrome::dark();

            workspace.present_roster_warnings(&mut chrome);

            assert!(chrome.dialog.is_none());
            assert!(workspace.pending_attention.is_none());
            let toast = chrome.alert_log.last().expect("fallback warning");
            assert_eq!(toast.title, "Agent blocked");
            assert_eq!(toast.body.as_deref(), Some("No details were provided."));
        }
    }
}
