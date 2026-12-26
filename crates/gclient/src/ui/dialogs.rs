// upstream: herdr v0.8.0 src/ui/dialogs.rs
//! Modal dialogs: confirm close, rename, and the Gobby attention respond
//! prompt. No plugin or repository-checkout dialogs.

use crate::app::{Backend, PaneId};
use crate::ui::chrome::Chrome;
use crate::ui::widgets::{
    action_button_row_rects, centered_popup_rect, modal_choice_rows, modal_description,
    panel_contrast_fg, render_action_button, render_modal_description, render_modal_header,
    render_modal_shell, render_panel_shell, ActionButtonSpec,
};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Frame;

pub mod alerts;
pub mod info;
pub mod orphans;
pub mod project;

const CONFIRM_CLOSE_POPUP_WIDTH: u16 = 64;
const CONFIRM_CLOSE_POPUP_HEIGHT: u16 = 6;
const RENAME_POPUP_WIDTH: u16 = 56;
const RENAME_POPUP_HEIGHT: u16 = 7;
/// The respond popup follows the terminal width between these bounds.
const RESPOND_POPUP_MIN_WIDTH: u16 = 64;
const RESPOND_POPUP_MAX_WIDTH: u16 = 120;
/// Respond rows besides the prompt, options, and input: header, gap, gap,
/// buttons, plus the two border rows.
const RESPOND_POPUP_BASE_HEIGHT: u16 = 6;
/// The prompt keeps at least two rows and shows up to twelve wrapped lines.
const RESPOND_PROMPT_MIN_ROWS: u16 = 2;
const RESPOND_PROMPT_MAX_ROWS: u16 = 12;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenameKind {
    Tab,
    Pane,
    Terminal,
    /// A project card's label; the id names the project.
    Project(String),
}

impl RenameKind {
    fn title(&self) -> &'static str {
        match self {
            RenameKind::Tab => "Rename tab",
            RenameKind::Pane => "Rename pane",
            RenameKind::Terminal => "Rename terminal",
            RenameKind::Project(_) => "Rename project",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseTarget {
    Pane(PaneId),
    Tab(String),
    Terminal(PaneId),
    /// A project without worktree children; the id names it.
    Project(String),
    /// A project and its worktree children; the id names the project.
    WorktreeGroup(String),
}

impl CloseTarget {
    fn noun(&self) -> &'static str {
        match self {
            CloseTarget::Pane(_) => "pane",
            CloseTarget::Tab(_) => "tab",
            CloseTarget::Terminal(_) => "terminal",
            CloseTarget::Project(_) => "project",
            CloseTarget::WorktreeGroup(_) => "worktree group",
        }
    }
}

/// The confirm-close scope line: how much the close destroys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseScope {
    Panes(usize),
    Tabs { tabs: usize, panes: usize },
    Group { workspaces: usize, panes: usize },
}

impl std::fmt::Display for CloseScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CloseScope::Panes(panes) => f.write_str(&project::plural(*panes, "pane")),
            CloseScope::Tabs { tabs, panes } => write!(
                f,
                "{}, {}",
                project::plural(*tabs, "tab"),
                project::plural(*panes, "pane")
            ),
            CloseScope::Group { workspaces, panes } => write!(
                f,
                "{}, {}",
                project::plural(*workspaces, "workspace"),
                project::plural(*panes, "pane")
            ),
        }
    }
}

/// One row of the open-worktree picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeChoice {
    pub worktree_id: String,
    pub branch: String,
    pub path: String,
}

/// One candidate row of the destroy-orphaned-terminals dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrphanRow {
    pub terminal_id: String,
    pub backend: Backend,
    /// The row title or the short terminal id.
    pub name: String,
    /// The Gobby session still owning the row's pane, when one does.
    pub owner: Option<String>,
    /// `HH:MM` of the row's last update, when the daemon sent one.
    pub last_seen: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dialog {
    NewGrid {
        rows: u8,
        cols: u8,
    },
    Daemon {
        url: String,
        gclient_version: String,
        daemon_version: Option<String>,
        health: String,
        last_roster_refresh: Option<std::time::Duration>,
        stages: Option<String>,
    },
    About {
        url: String,
        gclient_version: String,
        daemon_version: Option<String>,
        machine: String,
    },
    ConfirmClose {
        target: CloseTarget,
        title: String,
        scope: CloseScope,
    },
    /// Create a git checkout and register it; refusals show inline.
    NewProject {
        path: String,
        cursor: usize,
        error: Option<String>,
    },
    /// Open a git checkout, registering it only when needed.
    OpenProject {
        path: String,
        cursor: usize,
        error: Option<String>,
    },
    /// Create a client worktree of `project_id` from `base`.
    NewWorktree {
        project_id: String,
        branch: String,
        base: String,
        cursor: usize,
        base_focused: bool,
        error: Option<String>,
    },
    /// Pick one of the project's worktrees no tab shows.
    OpenWorktree {
        project_id: String,
        choices: Vec<WorktreeChoice>,
        selected: usize,
    },
    /// Pick which orphaned terminals to destroy; `checked` parallels `rows`.
    DestroyOrphans {
        rows: Vec<OrphanRow>,
        checked: Vec<bool>,
        selected: usize,
    },
    /// Delete a worktree checkout after its `tabs` and `panes` are closed.
    RemoveWorktree {
        worktree_id: String,
        branch: String,
        path: String,
        tabs: usize,
        panes: usize,
        error: Option<String>,
    },
    Rename {
        kind: RenameKind,
        value: String,
        cursor: usize,
    },
    /// The alert log, newest first, scrolled by `scroll` rows.
    Alerts {
        scroll: usize,
    },
    /// Answer an attention prompt: pick an option or type free text.
    Respond {
        entry_id: String,
        prompt: String,
        options: Vec<String>,
        /// The option Enter answers with. None until the user picks one, when
        /// this prompt replaced one that was open.
        selected: Option<usize>,
        text: String,
    },
}

/// Render `chrome.dialog`, if any, centred over `area`. Returns the button
/// rects the dialog drew, in its button order, so clicks can reach them.
pub fn render_dialog(frame: &mut Frame, area: Rect, chrome: &Chrome) -> Vec<Rect> {
    match &chrome.dialog {
        Some(Dialog::NewGrid { rows, cols }) => render_new_grid(frame, area, chrome, *rows, *cols),
        Some(Dialog::Daemon { .. }) => info::render_daemon(frame, area, chrome),
        Some(Dialog::About {
            url,
            gclient_version,
            daemon_version,
            machine,
        }) => info::render_about(
            frame,
            area,
            chrome,
            url,
            gclient_version,
            daemon_version.as_deref(),
            machine,
        ),
        Some(Dialog::ConfirmClose {
            target,
            title,
            scope,
        }) => render_confirm_close(frame, area, chrome, target, title, scope),
        Some(Dialog::Rename {
            kind,
            value,
            cursor,
        }) => render_rename(frame, area, chrome, kind, value, *cursor),
        Some(Dialog::NewProject {
            path,
            cursor,
            error,
        }) => {
            project::render_project_path(frame, area, chrome, path, *cursor, error.as_deref(), true)
        }
        Some(Dialog::OpenProject {
            path,
            cursor,
            error,
        }) => project::render_project_path(
            frame,
            area,
            chrome,
            path,
            *cursor,
            error.as_deref(),
            false,
        ),
        Some(Dialog::NewWorktree {
            branch,
            base,
            cursor,
            base_focused,
            error,
            ..
        }) => project::render_new_worktree(
            frame,
            area,
            chrome,
            branch,
            base,
            *cursor,
            *base_focused,
            error.as_deref(),
        ),
        Some(Dialog::OpenWorktree {
            choices, selected, ..
        }) => project::render_open_worktree(frame, area, chrome, choices, *selected),
        Some(Dialog::DestroyOrphans {
            rows,
            checked,
            selected,
        }) => orphans::render_destroy_orphans(frame, area, chrome, rows, checked, *selected),
        Some(Dialog::Alerts { scroll }) => alerts::render_alerts(frame, area, chrome, *scroll),
        Some(Dialog::RemoveWorktree {
            branch,
            path,
            tabs,
            panes,
            error,
            ..
        }) => project::render_remove_worktree(
            frame,
            area,
            chrome,
            branch,
            path,
            *tabs,
            *panes,
            error.as_deref(),
        ),
        Some(Dialog::Respond {
            prompt,
            options,
            selected,
            text,
            ..
        }) => render_respond(frame, area, chrome, prompt, options, *selected, text),
        None => Vec::new(),
    }
}

fn render_new_grid(
    frame: &mut Frame,
    area: Rect,
    chrome: &Chrome,
    rows: u8,
    cols: u8,
) -> Vec<Rect> {
    let p = &chrome.palette;
    let Some(inner) = render_modal_shell(frame, area, 44, 14, p) else {
        return Vec::new();
    };
    if inner.width < 8 || inner.height < 12 {
        return Vec::new();
    }
    render_modal_header(
        frame,
        Rect::new(inner.x + 1, inner.y, inner.width - 2, 1),
        "New grid",
        p,
    );

    let preview = Rect::new(inner.x + 2, inner.y + 1, inner.width - 4, 8);
    let rows = rows.clamp(1, 4) as u16;
    let cols = cols.clamp(1, 4) as u16;
    for row in 0..rows {
        for col in 0..cols {
            let x0 = preview.x + col * preview.width / cols;
            let x1 = preview.x + (col + 1) * preview.width / cols;
            let y0 = preview.y + row * preview.height / rows;
            let y1 = preview.y + (row + 1) * preview.height / rows;
            frame.render_widget(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(p.overlay0)),
                Rect::new(x0, y0, x1 - x0, y1 - y0),
            );
        }
    }
    frame.render_widget(
        Paragraph::new(format!("{rows} × {cols} shells")).style(Style::default().fg(p.text)),
        Rect::new(inner.x + 2, inner.y + 9, inner.width - 4, 1),
    );
    frame.render_widget(
        Paragraph::new("←→ columns · ↑↓ rows").style(Style::default().fg(p.overlay0)),
        Rect::new(inner.x + 2, inner.y + 10, inner.width - 4, 1),
    );
    frame.render_widget(
        Paragraph::new("enter create · esc cancel").style(Style::default().fg(p.overlay0)),
        Rect::new(inner.x + 2, inner.y + 11, inner.width - 4, 1),
    );
    Vec::new()
}

fn primary_button_style(chrome: &Chrome, bg: ratatui::style::Color) -> Style {
    Style::default()
        .fg(panel_contrast_fg(&chrome.palette))
        .bg(bg)
        .add_modifier(Modifier::BOLD)
}

fn secondary_button_style(chrome: &Chrome) -> Style {
    Style::default()
        .fg(chrome.palette.text)
        .bg(chrome.palette.surface0)
        .add_modifier(Modifier::BOLD)
}

/// Draw the confirm-close popup; returns the `[close, cancel]` button rects
/// it drew, or nothing when the popup does not fit.
pub fn render_confirm_close(
    frame: &mut Frame,
    area: Rect,
    chrome: &Chrome,
    target: &CloseTarget,
    title: &str,
    scope: &CloseScope,
) -> Vec<Rect> {
    let p = &chrome.palette;
    let Some(popup) =
        centered_popup_rect(area, CONFIRM_CLOSE_POPUP_WIDTH, CONFIRM_CLOSE_POPUP_HEIGHT)
    else {
        return Vec::new();
    };
    let Some(inner) = render_panel_shell(frame, popup, p.red, p.panel_bg) else {
        return Vec::new();
    };
    if inner.height < 3 {
        return Vec::new();
    }

    let warn = Style::default().fg(p.red).add_modifier(Modifier::BOLD);
    let dim = Style::default().fg(p.overlay0);
    let rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas::<4>(inner);

    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            format!(" Close {}?", target.noun()),
            warn,
        ))),
        rows[0],
    );
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                format!(" {title}"),
                Style::default().fg(p.text).add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!(" — {scope}"), dim),
        ])),
        rows[1],
    );

    let rects = action_button_row_rects(
        inner,
        &[
            ActionButtonSpec {
                hint: Some("↵"),
                label: "Close",
            },
            ActionButtonSpec {
                hint: Some("esc"),
                label: "Cancel",
            },
        ],
        2,
        3,
    );
    let [close_rect, cancel_rect] = rects[..] else {
        return Vec::new();
    };
    render_action_button(
        frame,
        close_rect,
        Some("↵"),
        "Close",
        primary_button_style(chrome, p.red),
    );
    render_action_button(
        frame,
        cancel_rect,
        Some("esc"),
        "Cancel",
        secondary_button_style(chrome),
    );
    vec![close_rect, cancel_rect]
}

pub fn render_rename(
    frame: &mut Frame,
    area: Rect,
    chrome: &Chrome,
    kind: &RenameKind,
    value: &str,
    cursor: usize,
) -> Vec<Rect> {
    let p = &chrome.palette;
    let Some(inner) = render_modal_shell(frame, area, RENAME_POPUP_WIDTH, RENAME_POPUP_HEIGHT, p)
    else {
        return Vec::new();
    };
    if inner.height < 4 {
        return Vec::new();
    }

    let rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .areas::<5>(inner);

    render_modal_header(frame, rows[0], kind.title(), p);

    let input_rect = Rect::new(rows[2].x, rows[2].y, rows[2].width, 1);
    frame.render_widget(Clear, input_rect);
    frame.render_widget(
        Paragraph::new(input_line(value, cursor)).style(Style::default().fg(p.text).bg(p.surface0)),
        input_rect,
    );

    let rects = action_button_row_rects(
        inner,
        &[
            ActionButtonSpec {
                hint: Some("↵"),
                label: "Save",
            },
            ActionButtonSpec {
                hint: Some("^c"),
                label: "Clear",
            },
            ActionButtonSpec {
                hint: Some("esc"),
                label: "Cancel",
            },
        ],
        2,
        3,
    );
    if let [save_rect, clear_rect, cancel_rect] = rects[..] {
        render_action_button(
            frame,
            save_rect,
            Some("↵"),
            "Save",
            primary_button_style(chrome, p.accent),
        );
        render_action_button(
            frame,
            clear_rect,
            Some("^c"),
            "Clear",
            secondary_button_style(chrome),
        );
        render_action_button(
            frame,
            cancel_rect,
            Some("esc"),
            "Cancel",
            secondary_button_style(chrome),
        );
    }
    rects
}

/// ` value` with a block cursor at `cursor` (a char index; past the end
/// appends the block).
fn input_line(value: &str, cursor: usize) -> Line<'static> {
    let cursor = cursor.min(value.chars().count());
    let before: String = value.chars().take(cursor).collect();
    let after: String = value.chars().skip(cursor).collect();
    Line::from(vec![
        Span::raw(format!(" {before}")),
        Span::raw("█"),
        Span::raw(after),
    ])
}

/// How the respond popup lays out inside `area`.
struct RespondLayout {
    width: u16,
    height: u16,
    prompt_rows: u16,
    option_rows: u16,
    /// One when the prompt takes free text, zero when it offers options: the
    /// input row is dead with options, so it is not drawn.
    input_rows: u16,
}

fn respond_layout(area: Rect, prompt: &str, options: &[String]) -> RespondLayout {
    let available = area.width.saturating_sub(4);
    // As wide as the terminal allows up to the cap, and no narrower than the
    // minimum unless the terminal itself is.
    let width = available
        .min(RESPOND_POPUP_MAX_WIDTH)
        .max(RESPOND_POPUP_MIN_WIDTH.min(available));
    let inner_width = width.saturating_sub(2);
    let prompt_rows = modal_description(prompt, Style::default())
        .line_count(inner_width)
        .min(u16::MAX as usize) as u16;
    let prompt_rows = prompt_rows.clamp(RESPOND_PROMPT_MIN_ROWS, RESPOND_PROMPT_MAX_ROWS);
    let option_rows = options.len().min(u16::MAX as usize) as u16;
    let input_rows = u16::from(options.is_empty());
    RespondLayout {
        width,
        height: RESPOND_POPUP_BASE_HEIGHT + prompt_rows + option_rows + 2 * input_rows,
        prompt_rows,
        option_rows,
        input_rows,
    }
}

/// The respond popup's `(width, height)` for `area`: the width follows the
/// terminal between the bounds, the prompt gets every wrapped line up to its
/// row cap, and the free-text input rows exist only without options.
pub fn respond_popup_size(area: Rect, prompt: &str, options: &[String]) -> (u16, u16) {
    let layout = respond_layout(area, prompt, options);
    (layout.width, layout.height)
}

pub fn render_respond(
    frame: &mut Frame,
    area: Rect,
    chrome: &Chrome,
    prompt: &str,
    options: &[String],
    selected: Option<usize>,
    text: &str,
) -> Vec<Rect> {
    let p = &chrome.palette;
    let layout = respond_layout(area, prompt, options);
    let Some(inner) = render_modal_shell(frame, area, layout.width, layout.height, p) else {
        return Vec::new();
    };
    if inner.height < 5 {
        return Vec::new();
    }

    let rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(layout.prompt_rows),
        Constraint::Length(layout.option_rows),
        Constraint::Length(layout.input_rows),
        Constraint::Length(layout.input_rows),
        Constraint::Min(0),
    ])
    .areas::<7>(inner);

    render_modal_header(frame, rows[0], "Respond", p);
    render_modal_description(frame, rows[2], prompt, Style::default().fg(p.text));

    for (idx, (option, rect)) in options
        .iter()
        .zip(modal_choice_rows(rows[3], options.len(), 1))
        .enumerate()
    {
        let is_selected = Some(idx) == selected;
        let marker = if is_selected { " ▸ " } else { "   " };
        let style = if is_selected {
            Style::default()
                .bg(p.surface0)
                .fg(p.text)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(p.subtext0)
        };
        frame.render_widget(
            Paragraph::new(format!("{marker}{option}")).style(style),
            rect,
        );
    }

    if options.is_empty() {
        let input_rect = rows[5];
        frame.render_widget(Clear, input_rect);
        let input = Line::from(vec![
            Span::styled(" > ", Style::default().fg(p.accent)),
            Span::raw(text.to_string()),
            Span::raw("█"),
        ]);
        frame.render_widget(
            Paragraph::new(input).style(Style::default().fg(p.text).bg(p.surface0)),
            input_rect,
        );
    }

    let rects = action_button_row_rects(
        inner,
        &[
            ActionButtonSpec {
                hint: Some("↵"),
                label: "Send",
            },
            ActionButtonSpec {
                hint: Some("esc"),
                label: "Cancel",
            },
        ],
        2,
        inner.height.saturating_sub(1),
    );
    if let [send_rect, cancel_rect] = rects[..] {
        render_action_button(
            frame,
            send_rect,
            Some("↵"),
            "Send",
            primary_button_style(chrome, p.accent),
        );
        render_action_button(
            frame,
            cancel_rect,
            Some("esc"),
            "Cancel",
            secondary_button_style(chrome),
        );
    }
    rects
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_line_places_cursor_by_char_index() {
        let line = input_line("héllo", 2);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, " hé█llo");
        let line = input_line("ab", 9);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, " ab█");
    }
}
