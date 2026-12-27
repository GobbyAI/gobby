//! upstream `src/ui.rs` (29), `src/ui/keybind_help.rs` (2), `src/ui/tab_surface.rs`
//! (2), and `src/ui/text.rs` (2) keep-set render tests.

use std::borrow::Cow;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use gobby_client::app::{
    route_modal_key, route_mouse, ContextMenuKind, ContextMenuState, MouseOutcome, PaneId,
    Workspace,
};
use gobby_client::daemon::{Checkout, ProjectRow, SidebarRows, SourceStatus};
use gobby_client::key_input::KeyInput;
use gobby_client::ui::chrome::{Chrome, Mode};
use gobby_client::ui::chrome_render::{
    copy_feedback_offset_for_toast, render_workspace, render_workspace_with,
};
use gobby_client::ui::dialogs::Dialog;
use gobby_client::ui::hit::{hit_test, Hit, SidebarSection};
use gobby_client::ui::keybind_help::{filter_help_entries, help_lines};
use gobby_client::ui::keymap::{HelpEntry, Keymap, DEFAULT_PREFIX};
use gobby_client::ui::menu_bar::MenuBarMenu;
use gobby_client::ui::pane_layout;
use gobby_client::ui::scrollbar::{
    pane_scrollbar_rect, scrollbar_offset_from_drag_row, scrollbar_offset_from_row,
    scrollbar_thumb, scrollbar_thumb_grab_offset, should_show_scrollbar,
};
use gobby_client::ui::settings::{
    SettingsRow, SidebarSide, SETTINGS_POPUP_HEIGHT, SETTINGS_POPUP_WIDTH,
};
use gobby_client::ui::sidebar::section_body_rect;
use gobby_client::ui::status::{
    render_copy_feedback, render_status_line, toast_notification_rect, Toast, ToastKind,
};
use gobby_client::ui::tab_surface::render_tab_surface;
use gobby_client::ui::tabs::{render_tab_bar, tab_label, TabBarHits};
use gobby_client::ui::text::{display_width, middle_elide, truncate_end};
use gobby_client::ui::widgets::centered_popup_rect;
use gobby_terminal::layout::{self, PaneInfo, ScrollMetrics};
use ratatui::backend::TestBackend;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier};
use ratatui::widgets::{Borders, Paragraph};
use ratatui::{Frame, Terminal};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::fixtures::{cell, rect_rows, render, screen};
use super::token_map::{palette, theme};

/// gclient reserves the frame's last row for its status line (control state,
/// focused terminal, mode); upstream had no such row, so every upstream
/// terminal-area height below is one row taller than gclient's for it.
const STATUS_ROWS: u16 = 1;

/// gclient holds row 0 for its menu bar; upstream had no such row.
const MENU_BAR_ROWS: u16 = 1;

/// gclient draws all four edges of every pane, a lone one included; upstream
/// left a lone pane bare, so its runtime was this much taller and wider.
const PANE_EDGES: u16 = 2;

/// gclient names the mode in its lowercase status line; upstream drew an
/// uppercase `PREFIX` badge in the tab-bar row or as a terminal overlay.
const PREFIX_INDICATOR: &str = "prefix";

/// gclient marks the selected roster row with `▸` (a non-colour cue); upstream's
/// selected workspace card left that column blank.
const SELECTED_MARK: &str = "▸";

/// gclient's blank roster state draws no glyph: a quiet, unassigned workspace
/// leaves its state cell empty; upstream's fresh workspace showed `·`.
const BLANK_DOT: &str = " ";

/// gclient joins multiple chords with `", "`; upstream's help used `" / "`.
const CHORD_SEPARATOR: &str = ", ";

/// upstream `PRODUCT_ANNOUNCEMENT_MODAL_SIZE`. Release notes are dropped, so the
/// announcement stands in as gclient's respond dialog (64x10 with no options).
const ANNOUNCEMENT_MODAL_SIZE: (u16, u16) = (64, 10);
/// The respond dialog's free text sits at inner row 2 (`popup.y + 3`); upstream's
/// announcement title sat at `popup.y + 1`.
const ANNOUNCEMENT_TITLE_ROW: u16 = 3;

/// upstream `ToastNotification { kind: Finished, title, context }`: gclient's
/// `Success` kind with the context as the body.
fn finished_toast(title: &str, context: &str) -> Toast {
    Toast {
        kind: ToastKind::Success,
        title: title.to_string(),
        body: Some(context.to_string()),
        target: None,
    }
}

/// upstream `Workspace::test_new(name)` per name: a roster terminal attached to
/// one pane each.
fn scripted(names: &[&str]) -> Workspace {
    let mut ws = Workspace::scripted();
    for name in names {
        ws.open_terminal(name, "native", "epoch")
            .expect("open scripted terminal");
    }
    ws
}

/// upstream `Workspace::test_new(name)` carried a git checkout: one project per
/// scripted terminal, named after it and checked out on `main`, the first
/// one focused.
fn with_projects(mut ws: Workspace) -> Workspace {
    let names = ws.roster_terminal_ids();
    let rows = SidebarRows {
        projects: names
            .iter()
            .map(|name| ProjectRow {
                id: format!("proj-{name}"),
                name: name.clone(),
                display_name: name.clone(),
                checkout: Some(Checkout {
                    machine_id: "local".to_string(),
                    root_path: format!("/repos/{name}"),
                }),
                ..ProjectRow::default()
            })
            .collect(),
        statuses: names
            .iter()
            .map(|name| {
                (
                    format!("proj-{name}"),
                    SourceStatus {
                        current_branch: Some("main".to_string()),
                        ..SourceStatus::default()
                    },
                )
            })
            .collect(),
        ..SidebarRows::default()
    };
    ws.daemon_mut().set_sidebar_rows(rows);
    if let Some(first) = names.first() {
        ws.select_project(format!("proj-{first}"));
    }
    ws.reconcile_subscribe_first().expect("install projects");
    ws
}

/// upstream `AppState::test_new()` with `active` pointing at `terminal`: one
/// auto-named tab showing that terminal's pane. upstream's sidebar is always on
/// screen, so gclient's is pinned.
fn chrome_for(ws: &Workspace, terminal: &str) -> Chrome {
    let mut chrome = Chrome::new(theme());
    chrome.sidebar.pinned = true;
    let pane = ws.pane_for_terminal(terminal).expect("terminal pane");
    chrome.open_tab(pane, "");
    chrome
}

/// upstream `Workspace::test_add_tab(Some(name))`: a new tab over the same pane.
fn add_tab(chrome: &mut Chrome, name: &str) -> usize {
    let pane = chrome.focused_pane().expect("focused pane");
    chrome.open_tab(pane, name);
    chrome.tabs().tabs.len() - 1
}

/// upstream `buffer_row_text`: one row of `area`, trailing spaces trimmed.
fn buffer_row_text(terminal: &Terminal<TestBackend>, area: Rect, row: u16) -> String {
    rect_rows(terminal, Rect::new(area.x, row, area.width, 1))
        .pop()
        .unwrap_or_default()
        .trim_end()
        .to_string()
}

/// Draw the whole frame the way the run loop does.
fn render_full(ws: &Workspace, chrome: &Chrome, area: Rect) -> Terminal<TestBackend> {
    render(area.width, area.height, |frame| {
        render_workspace(frame, ws, chrome);
    })
}

/// upstream read the mode badge from the tab-bar row or the last terminal row;
/// gclient shows the mode in the status line below the terminal area.
fn mode_row(chrome: &Chrome) -> Rect {
    chrome.view.status_rect
}

/// Bounding box of every cell drawn in `fg`: the copy-feedback box has a
/// `green` border, so this recovers upstream's `copy_feedback_rect`.
fn drawn_rect(terminal: &Terminal<TestBackend>, fg: Color) -> Rect {
    let buffer = terminal.backend().buffer();
    let mut bounds: Option<(u16, u16, u16, u16)> = None;
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            if buffer[(x, y)].fg != fg {
                continue;
            }
            bounds = Some(match bounds {
                None => (x, y, x, y),
                Some((x0, y0, x1, y1)) => (x0.min(x), y0.min(y), x1.max(x), y1.max(y)),
            });
        }
    }
    let (x0, y0, x1, y1) = bounds.expect("cells drawn in the given colour");
    Rect::new(x0, y0, x1 - x0 + 1, y1 - y0 + 1)
}

/// upstream `ViewState` tab geometry rebuilt from gclient's `TabBarHits`: gclient
/// stores only visible tabs, upstream kept one rect per tab (zero-width when
/// scrolled out) and an empty rect for each absent control.
struct TabView {
    tab_hit_areas: Vec<Rect>,
    tab_scroll_left_hit_area: Rect,
    tab_scroll_right_hit_area: Rect,
    new_tab_hit_area: Rect,
}

fn tab_view(ws: &Workspace, chrome: &Chrome, area: Rect) -> TabView {
    let Some(bar) = chrome.view.tab_bar_rect else {
        return TabView {
            tab_hit_areas: Vec::new(),
            tab_scroll_left_hit_area: Rect::default(),
            tab_scroll_right_hit_area: Rect::default(),
            new_tab_hit_area: Rect::default(),
        };
    };
    let mut hits = TabBarHits::default();
    render(area.width, area.height, |frame| {
        hits = render_tab_bar(frame, bar, ws, chrome);
    });
    let mut tab_hit_areas = vec![Rect::default(); chrome.tabs().tabs.len()];
    for (idx, rect) in &hits.tabs {
        tab_hit_areas[*idx] = *rect;
    }
    TabView {
        tab_hit_areas,
        tab_scroll_left_hit_area: hits.scroll_left.unwrap_or_default(),
        tab_scroll_right_hit_area: hits.scroll_right.unwrap_or_default(),
        new_tab_hit_area: hits.new_tab.unwrap_or_default(),
    }
}

/// upstream `TerminalRuntime::current_size()` for a background tab: the rows and
/// columns its pane would be given in this chrome's terminal area.
fn runtime_size(chrome: &Chrome, tab_idx: usize) -> (u16, u16) {
    let tab = &chrome.tabs().tabs[tab_idx];
    let (infos, _) = pane_layout::pane_geometry(
        tab,
        chrome.tab_focus(tab),
        chrome.viewer.is_zoomed(tab),
        chrome.view.terminal_area,
        &chrome.prefs,
    );
    let inner = infos.first().expect("pane info").inner_rect;
    (inner.height, inner.width)
}

/// upstream `frame_digest` over gclient's rendered cells: symbol, colours, and
/// modifiers of every cell, row-major.
fn frame_digest(terminal: &Terminal<TestBackend>) -> String {
    let mut hasher = Sha256::new();
    for cell in terminal.backend().buffer().content() {
        hasher.update(cell.symbol().as_bytes());
        hasher.update(format!("{:?}{:?}{:?}", cell.fg, cell.bg, cell.modifier).as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

/// upstream help label for a gclient action: upstream's workspace/agent nouns are
/// gclient's terminal/attention nouns (UPSTREAM.md keymap provenance).
fn upstream_help_label(name: &str) -> Option<&'static str> {
    Some(match name {
        "previous_terminal" => "previous workspace",
        "next_terminal" => "next workspace",
        "previous_attention" => "previous agent",
        "next_attention" => "next agent",
        "focus_attention" => "focus agent 1-9",
        "switch_project" => "switch workspace 1-9",
        "switch_tab" => "switch tab 1-9",
        "focus_pane_left" => "focus pane left",
        "focus_pane_down" => "focus pane down",
        "focus_pane_up" => "focus pane up",
        "focus_pane_right" => "focus pane right",
        _ => return None,
    })
}

type HelpRow = (String, Cow<'static, str>);

/// upstream `keybind_help_groups`: gclient's flat help table regrouped under
/// upstream's headings by action name. gclient has no custom commands
/// (`custom_command` is reserved and hidden), so that group is always empty.
fn keybind_help_groups(chrome: &Chrome) -> Vec<(&'static str, Vec<HelpRow>)> {
    const GROUPS: &[(&str, &[&str])] = &[
        (
            "workspaces / tabs",
            &[
                "new_terminal",
                "new_project",
                "rename_terminal",
                "close_terminal",
                "previous_terminal",
                "next_terminal",
                "previous_project",
                "next_project",
                "previous_attention",
                "next_attention",
                "focus_attention",
                "switch_project",
                "toggle_group",
                "new_tab",
                "rename_tab",
                "previous_tab",
                "next_tab",
                "switch_tab",
                "close_tab",
            ],
        ),
        (
            "panes",
            &[
                "focus_pane_left",
                "focus_pane_down",
                "focus_pane_up",
                "focus_pane_right",
                "split_vertical",
                "split_horizontal",
                "close_pane",
                "zoom",
            ],
        ),
        ("custom", &[]),
    ];
    let entries = chrome.keymap.help_entries();
    GROUPS
        .iter()
        .map(|(heading, names)| {
            let rows = entries
                .iter()
                .filter(|entry| names.contains(&entry.name))
                .map(|entry| {
                    let label = upstream_help_label(entry.name).unwrap_or(entry.description);
                    (entry.keys.clone(), Cow::Borrowed(label))
                })
                .collect();
            (*heading, rows)
        })
        .collect()
}

/// upstream `keybind_help_lines(&app)` flattened to text.
fn rendered_help_text(chrome: &Chrome) -> String {
    help_lines(chrome)
        .into_iter()
        .flat_map(|line| line.spans)
        .map(|span| span.content.into_owned())
        .collect::<Vec<_>>()
        .join("")
}

type HelpGroup = (&'static str, Vec<(&'static str, &'static str)>);

fn help_entry(key: &'static str, label: &'static str) -> (&'static str, &'static str) {
    (key, label)
}

/// upstream `filter_keybind_help_groups` over gclient's flat
/// `filter_help_entries`: each group's rows filter as help entries, empty
/// groups drop, and headings never match (gclient has none to match).
fn filter_keybind_help_groups(groups: Vec<HelpGroup>, query: &str) -> Vec<HelpGroup> {
    groups
        .into_iter()
        .filter_map(|(heading, rows)| {
            let entries = rows
                .iter()
                .map(|(key, label)| HelpEntry {
                    name: "",
                    description: label,
                    keys: key.to_string(),
                })
                .collect();
            let kept = filter_help_entries(entries, query);
            let rows: Vec<_> = rows
                .into_iter()
                .filter(|(key, label)| {
                    kept.iter()
                        .any(|entry| entry.keys == *key && entry.description == *label)
                })
                .collect();
            (!rows.is_empty()).then_some((heading, rows))
        })
        .collect()
}

parity_tests! {
    "src/ui.rs" => {
        fn copy_feedback_offset_only_increases_when_toast_rect_overlaps() {
            let area = Rect::new(0, 0, 80, 24);
            let feedback = "copied to clipboard";
            let toast = finished_toast("pi finished", "workspace · 1");
            let chrome = Chrome::new(theme());
            // gclient draws copy feedback bottom-centre only; the rect upstream
            // computed for the `TopCenter` / `BottomCenter` positions is read
            // back from the frame.
            let drawn = render(area.width, area.height, |frame| {
                render_copy_feedback(frame, area, &chrome, feedback);
            });
            let feedback_rect = drawn_rect(&drawn, palette().green);

            let top_right_toast = toast_notification_rect(area, &toast).expect("toast rect");
            assert_eq!(
                copy_feedback_offset_for_toast(feedback_rect, 0, top_right_toast),
                0
            );

            let bottom_center_toast = Rect::new(28, 21, 24, 3);
            assert_eq!(
                copy_feedback_offset_for_toast(feedback_rect, 0, bottom_center_toast),
                bottom_center_toast.height
            );
        }

        // Keep the pinned upstream test identity; Gobby uses project creation here.
        fn workspace_creation_dialog_renders_new_workspace_title() {
            let ws = scripted(&["one"]);
            let mut chrome = chrome_for(&ws, "one");
            chrome.mode = Mode::ProjectDialog;
            chrome.dialog = Some(Dialog::NewProject {
                path: "project".into(),
                cursor: "project".len(),
                error: None,
            });

            let area = Rect::new(0, 0, 80, 20);
            chrome.compute_view(&ws, area);
            let terminal = render_full(&ws, &chrome, area);
            let screen = (0..area.height)
                .map(|row| buffer_row_text(&terminal, area, row))
                .collect::<Vec<_>>()
                .join("\n");

            assert!(screen.contains("New project"), "{screen}");
            assert!(screen.contains("project"), "{screen}");
        }

        fn focused_pane_cursor_wins_during_terminal_render() {
            let ws = scripted(&["test", "test-right"]);
            let mut chrome = chrome_for(&ws, "test");
            let first_pane = ws.pane_for_terminal("test").expect("first pane");
            let second_pane = ws.pane_for_terminal("test-right").expect("second pane");
            chrome.open_pane(second_pane, "");
            assert!(chrome.focus_pane(first_pane));
            chrome.mode = Mode::Terminal;

            chrome.compute_view(&ws, Rect::new(0, 0, 80, 20));
            let focused = chrome
                .view
                .pane_infos
                .iter()
                .find(|info| chrome.pane_for_slot(info.id) == Some(first_pane))
                .expect("focused pane info")
                .clone();

            // The app shell paints each pane's grid and places the cursor
            // for the focused pane only; upstream's runtimes did that per pane.
            let mut terminal = render(80, 20, |frame| {
                let mut content = |frame: &mut Frame, rect: Rect, id: PaneId| {
                    let text = if id == first_pane { "left" } else { "r\nb" };
                    frame.render_widget(Paragraph::new(text), rect);
                    if chrome.focused_pane() == Some(id) {
                        frame.set_cursor_position((rect.x + 4, rect.y));
                    }
                };
                render_workspace_with(frame, &ws, &chrome, &mut content);
            });

            terminal
                .backend_mut()
                .assert_cursor_position((focused.inner_rect.x + 4, focused.inner_rect.y));
        }

        fn hide_tab_bar_when_single_tab_toggles_geometry_with_tab_count() {
            let ws = scripted(&["one"]);
            let mut chrome = chrome_for(&ws, "one");
            chrome.prefs.hide_tab_bar_when_single_tab = true;
            chrome.mode = Mode::Terminal;
            let area = Rect::new(0, 0, 80, 20);

            chrome.compute_view(&ws, area);
            let single_tab_terminal_area = chrome.view.terminal_area;
            let tabs = tab_view(&ws, &chrome, area);
            assert_eq!(chrome.view.tab_bar_rect, None);
            assert_eq!(
                single_tab_terminal_area,
                Rect::new(26, MENU_BAR_ROWS, 54, 20 - MENU_BAR_ROWS - STATUS_ROWS)
            );
            assert!(tabs.tab_hit_areas.is_empty());
            assert_eq!(tabs.new_tab_hit_area, Rect::default());

            add_tab(&mut chrome, "logs");
            chrome.compute_view(&ws, area);
            let tabs = tab_view(&ws, &chrome, area);

            assert_eq!(
                chrome.view.tab_bar_rect,
                Some(Rect::new(26, MENU_BAR_ROWS, 54, 1))
            );
            assert_eq!(
                chrome.view.terminal_area,
                Rect::new(26, MENU_BAR_ROWS + 1, 54, 19 - MENU_BAR_ROWS - STATUS_ROWS)
            );
            assert_eq!(tabs.tab_hit_areas.len(), 2);
            assert!(tabs.tab_hit_areas.iter().all(|rect| rect.width > 0));
            assert!(tabs.new_tab_hit_area.width > 0);

            assert!(chrome.close_focused().is_some());
            chrome.compute_view(&ws, area);
            let tabs = tab_view(&ws, &chrome, area);

            assert_eq!(chrome.view.terminal_area, single_tab_terminal_area);
            assert_eq!(chrome.view.tab_bar_rect, None);
            assert!(tabs.tab_hit_areas.is_empty());
            assert_eq!(tabs.new_tab_hit_area, Rect::default());
        }

        fn bottom_tab_bar_still_hides_when_single_tab() {
            let ws = scripted(&["one"]);
            let mut chrome = chrome_for(&ws, "one");
            chrome.prefs.hide_tab_bar_when_single_tab = true;
            // upstream also set `tab_bar_position = Bottom`; gclient has no
            // position and hides the single-tab bar regardless.
            chrome.mode = Mode::Prefix;

            chrome.compute_view(&ws, Rect::new(0, 0, 80, 20));
            assert_eq!(chrome.view.tab_bar_rect, None);
            assert_eq!(
                chrome.view.terminal_area,
                Rect::new(26, MENU_BAR_ROWS, 54, 20 - MENU_BAR_ROWS - STATUS_ROWS)
            );

            let terminal = render_full(&ws, &chrome, Rect::new(0, 0, 80, 20));
            let row = mode_row(&chrome);
            let mode_row = buffer_row_text(&terminal, row, row.y + row.height - 1);
            assert!(mode_row.contains(PREFIX_INDICATOR), "{mode_row}");
        }

        fn hide_tab_bar_when_single_tab_resizes_background_tabs_per_workspace() {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(async {
                    // upstream resized every workspace's background runtimes;
                    // gclient sizes a pane from the geometry its own chrome
                    // computes, so each upstream workspace is one chrome here.
                    let one_ws = scripted(&["one"]);
                    let mut one_tab_workspace = chrome_for(&one_ws, "one");
                    one_tab_workspace.prefs.hide_tab_bar_when_single_tab = true;

                    let two_ws = scripted(&["two"]);
                    let mut two_tab_workspace = chrome_for(&two_ws, "two");
                    two_tab_workspace.prefs.hide_tab_bar_when_single_tab = true;
                    let background_tab = add_tab(&mut two_tab_workspace, "logs");
                    two_tab_workspace.activate_tab(0);
                    two_tab_workspace.mode = Mode::Terminal;
                    one_tab_workspace.mode = Mode::Terminal;

                    one_tab_workspace.compute_view(&one_ws, Rect::new(0, 0, 80, 20));
                    two_tab_workspace.compute_view(&two_ws, Rect::new(0, 0, 80, 20));

                    let one_tab_size = runtime_size(&one_tab_workspace, 0);
                    let two_tab_size = runtime_size(&two_tab_workspace, background_tab);
                    assert_eq!(
                        one_tab_size,
                        (20 - MENU_BAR_ROWS - STATUS_ROWS - PANE_EDGES, 53 - PANE_EDGES)
                    );
                    assert_eq!(
                        two_tab_size,
                        (19 - MENU_BAR_ROWS - STATUS_ROWS - PANE_EDGES, 53 - PANE_EDGES)
                    );
                });
        }

        fn product_announcement_renders_above_config_diagnostic() {
            let ws = scripted(&["one"]);
            let mut chrome = chrome_for(&ws, "one");
            chrome.mode = Mode::Respond;
            // upstream's announcement modal (release notes, dropped) stands in
            // as the respond dialog carrying the announcement title.
            chrome.dialog = Some(Dialog::Respond {
                entry_id: "keybinding-v2".into(),
                prompt: "Keybinding syntax changed".into(),
                options: Vec::new(),
                selected: Some(0),
                text: String::new(),
            });
            // upstream's config-diagnostic bar is gone (D3); the warning is a
            // toast under the modal.
            chrome.notify(Toast::warning(
                "unsafe direct keybinding: keys.new_workspace = \"n\"",
            ));

            let area = Rect::new(0, 0, 44, 20);
            chrome.compute_view(&ws, area);
            let terminal = render_full(&ws, &chrome, area);

            let popup = centered_popup_rect(
                area,
                ANNOUNCEMENT_MODAL_SIZE.0,
                ANNOUNCEMENT_MODAL_SIZE.1,
            )
            .expect("announcement popup");
            let title_row = popup.y + ANNOUNCEMENT_TITLE_ROW;
            let row = buffer_row_text(&terminal, Rect::new(0, title_row, area.width, 1), title_row);

            assert!(row.contains("Keybinding syntax changed"));
            assert!(!row.contains("config warning"));
            assert!(!row.contains("unsafe direct keybinding"));
        }

        fn compute_view_clamps_sidebar_width_to_configured_max() {
            let ws = scripted(&["one"]);
            let mut chrome = chrome_for(&ws, "one");
            chrome.mode = Mode::Terminal;
            chrome.sidebar.max_width = 30;
            chrome.sidebar.width = 999;

            chrome.compute_view(&ws, Rect::new(0, 0, 100, 20));

            assert_eq!(chrome.view.sidebar_rect.width, 30);
        }

        fn compute_view_clamps_sidebar_width_to_configured_min() {
            let ws = scripted(&["one"]);
            let mut chrome = chrome_for(&ws, "one");
            chrome.mode = Mode::Terminal;
            chrome.sidebar.min_width = 22;
            chrome.sidebar.width = 5;

            chrome.compute_view(&ws, Rect::new(0, 0, 100, 20));

            assert_eq!(chrome.view.sidebar_rect.width, 22);
        }

        fn expanded_sidebar_workspace_rows_show_state_before_name_without_numbers() {
            // upstream's workspace carried a git checkout on `main`; gclient's
            // one-line project card shows the branch in its parenthetical.
            let ws = with_projects(scripted(&["one"]));
            let mut chrome = chrome_for(&ws, "one");
            chrome.sidebar.selected = 0;
            chrome.mode = Mode::Navigate;

            chrome.compute_view(&ws, Rect::new(0, 0, 80, 20));
            let terminal = render_full(&ws, &chrome, Rect::new(0, 0, 80, 20));

            // upstream `workspace_card_areas[0]`: the first card sits below the
            // projects band, left of the separator column.
            let sidebar = chrome.view.sidebar_rect;
            let projects = SidebarSection::Projects;
            let body = section_body_rect(
                chrome.view.sidebar_section_rects[projects.index()],
                projects,
                false,
            );
            let card = Rect::new(sidebar.x, body.y, sidebar.width - 1, 1);
            let line1 = buffer_row_text(&terminal, card, card.y);
            let line2 = buffer_row_text(&terminal, card, card.y + 1);

            assert!(
                line1.starts_with(&format!("{SELECTED_MARK}{BLANK_DOT} one (main)")),
                "{line1}"
            );
            assert!(!line1.contains("1 one"));
            // The card is one line: its blank row, then the agents band.
            assert_eq!(line2.trim(), "", "{line2}");
            let line3 = buffer_row_text(&terminal, card, card.y + 2);
            assert!(line3.starts_with(" Agents"), "{line3}");
        }

        fn tab_bar_dims_auto_named_tabs_and_emphasizes_custom_tabs() {
            let ws = scripted(&["test"]);
            let mut chrome = chrome_for(&ws, "test");
            add_tab(&mut chrome, "logs");
            chrome.mode = Mode::Terminal;

            let area = Rect::new(0, 0, 80, 20);
            chrome.compute_view(&ws, area);
            let terminal = render_full(&ws, &chrome, area);
            let tabs = tab_view(&ws, &chrome, area);

            let auto_rect = tabs.tab_hit_areas[0];
            let custom_rect = tabs.tab_hit_areas[1];
            let auto_style = cell(&terminal, auto_rect.x + 1, auto_rect.y).style();
            let custom_style = cell(&terminal, custom_rect.x + 1, custom_rect.y).style();

            let p = palette();
            assert_eq!(auto_style.fg, Some(p.band_ink.ink(p.subtext0)));
            assert_eq!(auto_style.bg, Some(p.band));
            assert!(!auto_style.add_modifier.contains(Modifier::DIM));
            assert_eq!(custom_style.fg, Some(p.selection_ink.text));
            assert_eq!(custom_style.bg, Some(p.selection));
            assert!(custom_style.add_modifier.contains(Modifier::BOLD));
        }

        fn tab_bar_uses_surface_dim_when_panel_background_resets() {
            let ws = scripted(&["test"]);
            let mut chrome = chrome_for(&ws, "test");
            add_tab(&mut chrome, "logs");
            chrome.palette.panel_bg = Color::Reset;
            chrome.mode = Mode::Terminal;

            let area = Rect::new(0, 0, 80, 20);
            chrome.compute_view(&ws, area);
            let terminal = render_full(&ws, &chrome, area);
            let tabs = tab_view(&ws, &chrome, area);

            let custom_rect = tabs.tab_hit_areas[1];
            let custom_style = cell(&terminal, custom_rect.x + 1, custom_rect.y).style();

            // gclient: the active tab always sits on the selection fill,
            // so a reset panel background changes nothing.
            assert_eq!(custom_style.bg, Some(palette().selection));
            assert_eq!(custom_style.fg, Some(palette().selection_ink.text));
            assert!(custom_style.add_modifier.contains(Modifier::BOLD));
        }

        fn new_tab_button_tracks_rightmost_tab_when_tabs_fit() {
            let ws = scripted(&["test"]);
            let mut chrome = chrome_for(&ws, "test");
            add_tab(&mut chrome, "logs");
            chrome.mode = Mode::Terminal;

            let area = Rect::new(0, 0, 80, 20);
            chrome.compute_view(&ws, area);
            let tabs = tab_view(&ws, &chrome, area);

            let last_visible = tabs
                .tab_hit_areas
                .iter()
                .rev()
                .find(|rect| rect.width > 0)
                .copied()
                .expect("last visible tab");

            // gclient: one rule column separates the last tab from `+`.
            assert_eq!(
                tabs.new_tab_hit_area.x,
                last_visible.x + last_visible.width + 1
            );
        }

        fn tab_bar_shows_scroll_controls_when_tabs_overflow() {
            let ws = scripted(&["test"]);
            let mut chrome = chrome_for(&ws, "test");
            for name in ["alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta"] {
                add_tab(&mut chrome, name);
            }
            chrome.activate_tab(0);
            chrome.mode = Mode::Terminal;
            chrome.tab_scroll_follow_active = false;
            chrome.tab_scroll = 2;

            let area = Rect::new(0, 0, 65, 20);
            chrome.compute_view(&ws, area);
            let tabs = tab_view(&ws, &chrome, area);

            assert!(tabs.tab_scroll_left_hit_area.width > 0);
            assert!(tabs.tab_scroll_right_hit_area.width > 0);
            assert_eq!(tabs.tab_hit_areas[0].width, 0);
            assert_eq!(tabs.tab_hit_areas[1].width, 0);
            assert!(tabs.tab_hit_areas[2].width > 0);
            assert!(tabs.new_tab_hit_area.width > 0);

            // gclient: the new-tab button stays at the right end with the
            // right count one rule column before it, and every tab shown is
            // whole; each label is under the twelve-column minimum.
            assert_eq!(tabs.new_tab_hit_area.right(), area.right());
            assert_eq!(
                tabs.tab_scroll_right_hit_area.right() + 1,
                tabs.new_tab_hit_area.x
            );
            let shown: Vec<Rect> = tabs
                .tab_hit_areas
                .iter()
                .copied()
                .filter(|rect| rect.width > 0)
                .collect();
            assert!(shown.iter().all(|rect| rect.width == 12), "{shown:?}");
            let last_visible = shown.last().expect("last visible tab");
            assert!(last_visible.right() <= tabs.tab_scroll_right_hit_area.x);
        }

        fn tab_bar_clamps_manual_scroll_at_last_visible_tab() {
            let ws = scripted(&["test"]);
            let mut chrome = chrome_for(&ws, "test");
            for name in [
                "one", "two", "three", "four", "five", "six", "seven", "eight",
            ] {
                add_tab(&mut chrome, name);
            }
            chrome.activate_tab(0);
            chrome.mode = Mode::Terminal;
            chrome.tab_scroll_follow_active = false;
            chrome.tab_scroll = usize::MAX;

            let area = Rect::new(0, 0, 65, 20);
            chrome.compute_view(&ws, area);
            let tabs = tab_view(&ws, &chrome, area);

            let last_idx = chrome.tabs().tabs.len() - 1;
            assert!(tabs.tab_hit_areas[last_idx].width > 0);
            let clamped_scroll = chrome.tab_scroll;

            // upstream `scroll_tabs_right`; gclient has no tab-scroll action yet,
            // so the saturating step stands in for it.
            chrome.tab_scroll = chrome.tab_scroll.saturating_add(1);
            let tabs = tab_view(&ws, &chrome, area);

            assert_eq!(chrome.tab_scroll, clamped_scroll);
            assert!(tabs.tab_hit_areas[last_idx].width > 0);
        }

        fn pane_scrollbar_rect_uses_reserved_rightmost_column() {
            let info = PaneInfo {
                id: layout::PaneId::from_raw(1),
                rect: Rect::new(0, 0, 12, 8),
                inner_rect: Rect::new(1, 1, 9, 6),
                scrollbar_rect: Some(Rect::new(10, 1, 1, 6)),
                borders: Borders::ALL,
                is_focused: true,
            };

            assert_eq!(pane_scrollbar_rect(&info), Some(Rect::new(10, 1, 1, 6)));
        }

        fn compute_view_reserves_terminal_column_when_pane_scrollbar_is_visible() {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(async {
                    let mut ws = scripted(&["test"]);
                    let pane_id = ws.pane_for_terminal("test").expect("pane");
                    // upstream fed five lines into a four-row runtime; gclient's
                    // daemon reports the resulting scrollback instead.
                    ws.apply_scroll_applied(pane_id, 0, 1);
                    let mut chrome = chrome_for(&ws, "test");

                    chrome.compute_view(&ws, Rect::new(0, 0, 40, 12));

                    let info = chrome.view.pane_infos.first().expect("pane info");
                    assert_eq!(
                        info.inner_rect.width + 1 + PANE_EDGES,
                        chrome.view.terminal_area.width
                    );
                    assert_eq!(
                        info.scrollbar_rect,
                        Some(Rect::new(
                            info.inner_rect.x + info.inner_rect.width,
                            info.inner_rect.y,
                            1,
                            info.inner_rect.height,
                        ))
                    );
                });
        }

        fn scrollbar_stays_hidden_without_scrollback() {
            let metrics = ScrollMetrics {
                offset_from_bottom: 0,
                max_offset_from_bottom: 0,
                viewport_rows: 5,
            };

            assert!(!should_show_scrollbar(metrics));
        }

        fn scrollbar_shows_with_scrollback() {
            let metrics = ScrollMetrics {
                offset_from_bottom: 0,
                max_offset_from_bottom: 20,
                viewport_rows: 5,
            };

            assert!(should_show_scrollbar(metrics));
        }

        fn scrollbar_thumb_reaches_bottom_when_scrolled_to_bottom() {
            let metrics = ScrollMetrics {
                offset_from_bottom: 0,
                max_offset_from_bottom: 20,
                viewport_rows: 5,
            };
            let track = Rect::new(9, 4, 1, 5);

            let thumb = scrollbar_thumb(metrics, track).expect("thumb");
            assert_eq!(thumb.top + thumb.len, track.y + track.height);
        }

        fn scrollbar_offset_mapping_hits_top_middle_and_bottom() {
            let metrics = ScrollMetrics {
                offset_from_bottom: 0,
                max_offset_from_bottom: 20,
                viewport_rows: 5,
            };
            let track = Rect::new(9, 4, 1, 5);

            assert_eq!(scrollbar_offset_from_row(metrics, track, 4), 20);
            assert_eq!(scrollbar_offset_from_row(metrics, track, 6), 10);
            assert_eq!(scrollbar_offset_from_row(metrics, track, 8), 0);
        }

        fn dragging_from_current_thumb_row_preserves_offset() {
            let metrics = ScrollMetrics {
                offset_from_bottom: 7,
                max_offset_from_bottom: 20,
                viewport_rows: 5,
            };
            let track = Rect::new(9, 4, 1, 8);
            let thumb = scrollbar_thumb(metrics, track).expect("thumb");
            let row = thumb.top + thumb.len / 2;
            let grab = scrollbar_thumb_grab_offset(metrics, track, row).expect("grab");

            assert_eq!(scrollbar_offset_from_drag_row(metrics, track, row, grab), 7);
        }

        fn prefix_mode_renders_prefix_indicator() {
            let ws = scripted(&["one"]);
            let mut chrome = chrome_for(&ws, "one");
            chrome.mode = Mode::Prefix;
            // upstream `render_prefix_overlay` over the terminal area; gclient
            // shows the mode in the status line.
            let area = Rect::new(0, 0, 60, 4);
            let terminal = render(60, 4, |frame| {
                render_status_line(frame, area, &ws, &chrome);
            });

            let rendered = screen(&terminal);
            assert!(rendered.contains(PREFIX_INDICATOR));
        }

        fn keybind_help_shows_unset_for_optional_actions() {
            let chrome = Chrome::new(theme());
            let groups = keybind_help_groups(&chrome);

            let workspace_tab = groups
                .iter()
                .find(|(name, _)| *name == "workspaces / tabs")
                .expect("workspace tab group")
                .1
                .clone();
            let panes = groups
                .iter()
                .find(|(name, _)| *name == "panes")
                .expect("panes group")
                .1
                .clone();

            assert!(workspace_tab
                .iter()
                .any(|(key, label)| key == "unset" && label.as_ref() == "previous workspace"));
            assert!(workspace_tab
                .iter()
                .any(|(key, label)| key == "unset" && label.as_ref() == "next workspace"));
            assert!(workspace_tab
                .iter()
                .any(|(key, label)| key == "unset" && label.as_ref() == "previous agent"));
            assert!(workspace_tab
                .iter()
                .any(|(key, label)| key == "unset" && label.as_ref() == "next agent"));
            assert!(workspace_tab
                .iter()
                .any(|(key, label)| key == "unset" && label.as_ref() == "focus agent 1-9"));
            assert!(workspace_tab
                .iter()
                .any(|(key, label)| key == "unset" && label.as_ref() == "switch workspace 1-9"));
            assert!(panes
                .iter()
                .any(|(key, label)| key == "prefix+h" && label.as_ref() == "focus pane left"));
            assert!(panes
                .iter()
                .any(|(key, label)| key == "prefix+j" && label.as_ref() == "focus pane down"));
            assert!(panes
                .iter()
                .any(|(key, label)| key == "prefix+k" && label.as_ref() == "focus pane up"));
            assert!(panes
                .iter()
                .any(|(key, label)| key == "prefix+l" && label.as_ref() == "focus pane right"));
        }

        // TODO(#20201): upstream binds two custom commands here (`prefix+alt+g`
        // -> lazygit described "open lazygit", `prefix+alt+h` -> a shell
        // command with no description, labelled "custom command"). gclient
        // reserves `custom_command` and hides it from help until the
        // plugin-menu plan lands a way to bind them; the upstream expectations
        // below stay verbatim for that day.
        #[deferred = "TODO(#20201): custom_command help is hidden until the plugin-menu plan lands"]
        fn keybind_help_shows_custom_command_descriptions() {
            let chrome = Chrome::new(theme());

            let groups = keybind_help_groups(&chrome);
            let custom = groups
                .iter()
                .find(|(name, _)| *name == "custom")
                .expect("custom group")
                .1
                .clone();
            assert!(custom
                .iter()
                .any(|(key, label)| key == "prefix+alt+g" && label.as_ref() == "open lazygit"));
            assert!(custom
                .iter()
                .any(|(key, label)| key == "prefix+alt+h" && label.as_ref() == "custom command"));

            let rendered_help = rendered_help_text(&chrome);
            assert!(rendered_help.contains("open lazygit"));
            assert!(rendered_help.contains("custom command"));
        }

        fn keybind_help_compacts_multiple_indexed_ranges() {
            let keymap = Keymap::from_toml(
                r#"
[bindings]
switch_tab = ["prefix+1..9", "alt+1..9"]
switch_project = "ctrl+1..9"
"#,
                DEFAULT_PREFIX,
            )
            .expect("config parses");

            let mut chrome = Chrome::new(theme());
            chrome.keymap = keymap;

            let workspace_tab = keybind_help_groups(&chrome)
                .into_iter()
                .find(|(name, _)| *name == "workspaces / tabs")
                .expect("workspace tab group")
                .1;

            let switch_tab_key = workspace_tab
                .iter()
                .find(|(_, label)| label.as_ref() == "switch tab 1-9")
                .map(|(key, _)| key.as_str())
                .expect("switch tab help entry");
            let switch_workspace_key = workspace_tab
                .iter()
                .find(|(_, label)| label.as_ref() == "switch workspace 1-9")
                .map(|(key, _)| key.as_str())
                .expect("switch workspace help entry");

            assert_eq!(
                switch_tab_key,
                format!("prefix+1..9{CHORD_SEPARATOR}alt+1..9")
            );
            assert_eq!(switch_workspace_key, "ctrl+1..9");
        }
    }
    "src/ui/keybind_help.rs" => {
        fn keybind_help_filter_matches_labels_case_insensitively() {
            let filtered = filter_keybind_help_groups(groups(), "WoRk");

            assert_eq!(filtered.len(), 1);
            assert_eq!(filtered[0].0, "workspaces / tabs");
            assert_eq!(filtered[0].1.len(), 1);
            assert_eq!(filtered[0].1[0].1, "workspace navigation");
        }

        fn keybind_help_filter_matches_shortcuts_without_matching_group_headings() {
            let filtered = filter_keybind_help_groups(groups(), "x");

            assert_eq!(filtered.len(), 1);
            assert_eq!(filtered[0].0, "panes");
            assert_eq!(filtered[0].1.len(), 1);
            assert_eq!(filtered[0].1[0].1, "close pane");

            assert!(filter_keybind_help_groups(groups(), "panes").is_empty());
        }
    }
    "src/ui/tab_surface.rs" => {
        fn explicit_surface_layout_drives_render_cursor_and_hyperlinks() {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(async {
                    // upstream's workspace name lives on the sidebar; gclient's
                    // counterpart is the project id.
                    let mut ws = scripted(&["left", "right"]);
                    ws.select_project("shell-workspace");
                    let left = ws.pane_for_terminal("left").expect("left pane");
                    let right = ws.pane_for_terminal("right").expect("right pane");
                    let mut chrome = chrome_for(&ws, "left");
                    chrome.open_pane(right, "");
                    chrome.mode = Mode::Terminal;

                    let full_area = Rect::new(0, 0, 106, 20);
                    chrome.compute_view(&ws, full_area);
                    let area = chrome.view.terminal_area;
                    assert_eq!(
                        area,
                        Rect::new(26, MENU_BAR_ROWS + 1, 80, 19 - MENU_BAR_ROWS - STATUS_ROWS)
                    );
                    assert_eq!(chrome.view.pane_infos.len(), 2);
                    assert!(!chrome.view.split_borders.is_empty());

                    // gclient renders from `chrome.view` and has no separate
                    // surface parameter, hyperlink registry, or runtime cursor;
                    // the content hook paints the grids the runtimes held.
                    let surface = chrome
                        .view
                        .tab_bar_rect
                        .map_or(area, |tabs| tabs.union(area));
                    let terminal = render(full_area.width, full_area.height, |frame| {
                        let mut content = |frame: &mut Frame, rect: Rect, id: PaneId| {
                            let text = if id == left { "LEFT" } else { "RIGHT" };
                            frame.render_widget(Paragraph::new(text), rect);
                        };
                        render_tab_surface(frame, surface, &ws, &chrome, &mut content);
                    });

                    let rendered = screen(&terminal);
                    assert!(rendered.contains("LEFT"), "surface: {rendered:?}");
                    assert!(rendered.contains("RIGHT"), "surface: {rendered:?}");
                    assert!(!rect_rows(&terminal, area).join("\n").contains("shell-workspace"));
                });
        }

        fn desktop_full_app_semantic_frame_is_characterized() {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(async {
                    let mut ws = scripted(&["left", "right"]);
                    ws.select_project("characterization");
                    let left = ws.pane_for_terminal("left").expect("left pane");
                    let right = ws.pane_for_terminal("right").expect("right pane");
                    // A scripted terminal is opened under a name, so both panes
                    // would sit on rung 1 of the label ladder and this frame
                    // would say nothing about the rest of it. The right pane
                    // gives its name up and is left with what the daemon saw in
                    // its foreground, which puts rungs 1 and 3 in the one frame
                    // this suite characterizes.
                    let pane = ws.pane_mut(right);
                    pane.label = None;
                    pane.command = Some("nvim".to_string());
                    let mut chrome = chrome_for(&ws, "left");
                    add_tab(&mut chrome, "logs");
                    chrome.activate_tab(0);
                    chrome.open_pane(right, "");
                    chrome.mode = Mode::Terminal;

                    let area = Rect::new(0, 0, 106, 20);
                    chrome.compute_view(&ws, area);
                    let mut terminal = render(area.width, area.height, |frame| {
                        let mut content = |frame: &mut Frame, rect: Rect, id: PaneId| {
                            let text = if id == left { "LINK" } else { "RIGHT\nPANE" };
                            frame.render_widget(Paragraph::new(text), rect);
                            if chrome.focused_pane() == Some(id) {
                                frame.set_cursor_position((rect.x + 4, rect.y));
                            }
                        };
                        render_workspace_with(frame, &ws, &chrome, &mut content);
                    });

                    let frame = terminal.backend().buffer().area;
                    assert_eq!((frame.width, frame.height), (106, 20));
                    assert_eq!(
                        chrome.view.sidebar_rect,
                        Rect::new(0, MENU_BAR_ROWS, 26, 20 - MENU_BAR_ROWS - STATUS_ROWS)
                    );
                    assert_eq!(
                        chrome.view.tab_bar_rect,
                        Some(Rect::new(26, MENU_BAR_ROWS, 80, 1))
                    );
                    assert_eq!(
                        chrome.view.terminal_area,
                        Rect::new(26, MENU_BAR_ROWS + 1, 80, 19 - MENU_BAR_ROWS - STATUS_ROWS)
                    );
                    assert_eq!(chrome.view.pane_infos.len(), 2);
                    assert!(!chrome.view.split_borders.is_empty());
                    let focused = chrome
                        .view
                        .pane_infos
                        .iter()
                        .find(|info| info.is_focused)
                        .expect("focused pane info")
                        .inner_rect;
                    terminal
                        .backend_mut()
                        .assert_cursor_position((focused.x + 4, focused.y));
                    // upstream pinned its own frame bytes; gclient's frame is
                    // characterized the same way against its own render.
                    // Rehashed when the status line gained the transport
                    // field, again when the control indicator became a
                    // bracketed button, and again when a frameless pane began
                    // naming its wait (2.3), again when the sidebar became
                    // project cards over agent rows (3.1), and again when the
                    // agents header gained its sort label over two-line rows
                    // (3.2), and again when the status line began naming the
                    // prefix outside peer, again when the sidebar split
                    // into machines, projects, sessions and agents, and
                    // again when the sidebar became bands over one-line
                    // cards with the runs nested under their sessions and
                    // the hub row took the pinned test host name (#22203),
                    // and again when the sessions band traded its scope and
                    // sort controls for one `[view]` menu (#22209), and again
                    // when the right pane gave up its name so the label ladder
                    // reaches this frame (#22536), and again when every band
                    // gained a blank row above it and the rows took the pane
                    // address and backend tokens (#22572), and again when pane
                    // chrome moved to the pane edges (#22617), and again when
                    // row 0 went to the menu bar, the status line spanned the
                    // frame and every pane drew its four edges, and again when
                    // the sidebar edge took overlay0 (#22745), and again when
                    // row 0 drew the menu bar titles and the status hint
                    // moved to the right edge (#22746), and again when the
                    // sidebar split Agents and bare Terminals (#22748), agent
                    // and terminal rows gained their final content (#22749),
                    // and tabs gained project labels and neutral styling (#22750),
                    // then the configurable segments and attention count
                    // populated the status row (#22752), and the separate
                    // agent and bare-terminal totals joined it (#22941), and
                    // lines drew under the menu bar and the tabs while the
                    // sidebar edge lost its glyph, then the menus, tab labels
                    // and agent rows took their approved wording, and the
                    // status row traded its totals and placeholders for this
                    // machine's agents by legend class, and Terminals rows
                    // took the pane's address at their right edge over a
                    // blank directory line, and pane corners took V18's
                    // glyph-led title top left and the address alone bottom
                    // right, and Dark painted its own ground under every
                    // default cell (#22944), and the row under the menu bar
                    // dropped its rule for bare theme ground (#22986), and
                    // the sandbox mark led the address (#23049 option A), then
                    // left these records-free panes unmarked (`gclient` alone,
                    // #23096), then section headings went bold with no fill
                    // or selector and a rule set `+` apart from the last tab
                    // (#23120), then the Terminals address took subtext0
                    // (#23280 Option B) and section headings regained a
                    // surface_dim band (#23280), then headings, the tab row
                    // and the menu bar took the theme's header fill, the
                    // active tab its selection fill, and the unfocused pane
                    // its own fill, its scrollbar lane included (#23416), then
                    // the menu bar stepped off that fill onto its own bar
                    // (#23626 C), then blank states drew no glyph and pane
                    // titles kept their state cell (#25790), then the status bar
                    // matched inactive tabs and the sidebar edge matched the
                    // menu bar (#27495), then the Agents heading gained
                    // its sort control (#27493): 4.1.3
                    // requires a glyph change to fail here, so this digest
                    // moves only alongside a deliberate render change.
                    assert_eq!(
                        frame_digest(&terminal),
                        "bb0c07e9b727e2a3eeb27c41b5eeaa1df0ff01a20503a20cb3b4086d96e58bb0",
                        "the frame moved; read it against the boards before pinning:\n{}",
                        rect_rows(&terminal, frame).join("\n")
                    );
                });
        }
    }
    "src/ui/text.rs" => {
        fn truncate_end_uses_display_width() {
            let text = truncate_end("提交 gobby 的反馈", 16);

            assert_eq!(text, "提交 gobby 的反…");
            assert!(display_width(&text) <= 16);
        }

        fn middle_elide_uses_display_width() {
            let text = middle_elide("重构用户认证模块并迁移到统一登录服务", 12);

            assert!(text.contains('…'));
            assert!(display_width(&text) <= 12);
        }
    }
}

// ---------------------------------------------------------- gclient frame

#[test]
fn hidden_sidebar_uses_full_width_terminal_area() {
    // gclient starts with the sidebar hidden: row 0 is held for the menu
    // bar, the status line takes the last row, and the tab bar and the
    // panes take every column between them.
    let ws = scripted(&["one"]);
    let mut chrome = Chrome::new(theme());
    let pane = ws.pane_for_terminal("one").expect("terminal pane");
    chrome.open_tab(pane, "");
    chrome.compute_view(&ws, Rect::new(0, 0, 80, 20));

    let view = &chrome.view;
    assert_eq!(view.sidebar_rect.width, 0);
    assert_eq!(view.menu_bar_rect, Rect::new(0, 0, 80, 1));
    assert_eq!(view.status_rect, Rect::new(0, 19, 80, 1));
    assert_eq!(view.tab_bar_rect, Some(Rect::new(0, 1, 80, 1)));
    assert_eq!(view.terminal_area, Rect::new(0, 2, 80, 17));
}

#[test]
fn overlay_covers_34_columns_without_moving_panes() {
    // Unpinned, the sidebar opens as an overlay: 34 columns on its side,
    // from the tab bar row to the row above the status line, over panes
    // that keep the columns they have with it rolled up.
    let ws = scripted(&["one"]);
    let mut chrome = Chrome::new(theme());
    let pane = ws.pane_for_terminal("one").expect("terminal pane");
    chrome.open_tab(pane, "");
    let area = Rect::new(0, 0, 80, 20);
    chrome.compute_view(&ws, area);
    let rolled_up = chrome.view.terminal_area;

    chrome.sidebar.overlay = true;
    chrome.mode = Mode::Navigate;
    let terminal = render_with_hits(&ws, &mut chrome, area);
    assert_eq!(chrome.view.sidebar_rect, Rect::new(0, 1, 34, 18));
    assert_eq!(chrome.view.terminal_area, rolled_up);
    assert_eq!(
        chrome.view.sidebar_divider_x, None,
        "an overlay has no drag edge"
    );
    // Its edge column is bare (no separator glyph), the pane's corner under
    // it is gone, and it takes the clicks on the tab bar row it covers.
    assert_eq!(cell(&terminal, 33, 5).symbol(), " ");
    assert_eq!(cell(&terminal, 0, 18).symbol(), " ");
    assert_eq!(hit_test(&chrome.view, 2, 2), Hit::SidebarEmpty);

    chrome.sidebar.side = SidebarSide::Right;
    let terminal = render_with_hits(&ws, &mut chrome, area);
    assert_eq!(chrome.view.sidebar_rect, Rect::new(46, 1, 34, 18));
    assert_eq!(chrome.view.terminal_area, rolled_up);
    assert_eq!(cell(&terminal, 46, 5).symbol(), " ");

    // Pinned, it is a column on its side and the content takes the rest.
    chrome.sidebar.overlay = false;
    chrome.sidebar.pinned = true;
    chrome.compute_view(&ws, area);
    assert_eq!(chrome.view.sidebar_rect, Rect::new(54, 1, 26, 18));
    assert_eq!(chrome.view.tab_bar_rect, Some(Rect::new(0, 1, 54, 1)));
    assert_eq!(chrome.view.terminal_area, Rect::new(0, 2, 54, 17));
    assert_eq!(chrome.view.sidebar_divider_x, Some(54));
    chrome.sidebar.side = SidebarSide::Left;
    chrome.compute_view(&ws, area);
    assert_eq!(chrome.view.sidebar_rect, Rect::new(0, 1, 26, 18));
    assert_eq!(chrome.view.terminal_area, Rect::new(26, 2, 54, 17));
    assert_eq!(chrome.view.sidebar_divider_x, Some(25));
}

#[test]
fn overlay_rolls_up_on_escape_and_pane_focus() {
    let ws = scripted(&["one", "two"]);
    let one = ws.pane_for_terminal("one").expect("pane one");
    let two = ws.pane_for_terminal("two").expect("pane two");
    let mut chrome = Chrome::new(theme());
    chrome.open_pane(one, "split");
    chrome.open_pane(two, "split");
    let esc = KeyInput {
        key: KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        bytes: Vec::new(),
    };

    // The overlay holds the keyboard in navigate mode, so the focused pane
    // shows no cursor under it; Esc rolls it up.
    chrome.sidebar.overlay = true;
    chrome.mode = Mode::Navigate;
    assert_eq!(chrome.cursor_pane(), None);
    route_modal_key(&ws, &mut chrome, &esc);
    assert!(!chrome.sidebar.overlay);
    assert_eq!(chrome.mode, Mode::Terminal);
    assert!(chrome.focused_pane().is_some());
    assert_eq!(chrome.cursor_pane(), chrome.focused_pane());

    // Focusing a pane rolls it up too, and hands the keyboard back.
    chrome.sidebar.overlay = true;
    chrome.mode = Mode::Navigate;
    assert!(chrome.focus_pane(one));
    assert!(!chrome.sidebar.overlay);
    assert_eq!(chrome.mode, Mode::Terminal);

    // Enter takes the row under the cursor, even with no row to take.
    chrome.sidebar.overlay = true;
    chrome.mode = Mode::Navigate;
    let enter = KeyInput {
        key: KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        bytes: Vec::new(),
    };
    route_modal_key(&ws, &mut chrome, &enter);
    assert!(!chrome.sidebar.overlay);
    assert_eq!(chrome.mode, Mode::Terminal);
}

#[test]
fn overlay_rolls_up_once_the_terminal_takes_the_keys() {
    // A menu or the settings raised over the overlay take the keys in their
    // turn. Dismissed, they hand them to the terminal, and the next frame
    // rolls the overlay up: left drawn, it took the terminal's clicks and
    // hid its cursor.
    let ws = scripted(&["one"]);
    let pane = ws.pane_for_terminal("one").expect("pane one");
    let mut chrome = Chrome::new(theme());
    chrome.open_tab(pane, "");
    let area = Rect::new(0, 0, 80, 20);
    let esc = KeyInput {
        key: KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        bytes: Vec::new(),
    };

    for raised in [Mode::ContextMenu, Mode::Settings] {
        chrome.sidebar.overlay = true;
        chrome.mode = raised;
        chrome.menu = (raised == Mode::ContextMenu).then(|| ContextMenuState {
            kind: ContextMenuKind::Global,
            anchor: (40, 5),
            items: Vec::new(),
            selected: 0,
            item_rects: Vec::new(),
            parent: None,
        });
        chrome.compute_view(&ws, area);
        let terminal_area = chrome.view.terminal_area;
        assert_eq!(chrome.view.sidebar_rect.width, 34, "{raised:?} over it");
        assert_eq!(chrome.cursor_pane(), None, "{raised:?} over it");

        route_modal_key(&ws, &mut chrome, &esc);
        assert_eq!(chrome.mode, Mode::Terminal, "{raised:?} dismissed");
        chrome.compute_view(&ws, area);
        assert!(!chrome.sidebar.overlay, "{raised:?} dismissed");
        assert_eq!(chrome.view.sidebar_rect.width, 0, "{raised:?} dismissed");
        assert_eq!(
            chrome.view.terminal_area, terminal_area,
            "{raised:?} dismissed"
        );
        assert!(
            matches!(hit_test(&chrome.view, 2, 5), Hit::Pane { .. }),
            "{raised:?} dismissed: the pane takes the click"
        );
        assert_eq!(chrome.cursor_pane(), Some(pane), "{raised:?} dismissed");
    }
}

// ------------------------------------------------------- gclient hit map
//
// gclient-only: upstream wrote its hit rects back from `render`; gclient carries
// them through `ChromeHits` into `ViewState::apply_hits`. These pin the rects
// to the cells the renderers actually drew.

/// Draw the whole frame the way the run loop does and write the hits back.
fn render_with_hits(ws: &Workspace, chrome: &mut Chrome, area: Rect) -> Terminal<TestBackend> {
    chrome.compute_view(ws, area);
    let mut hits = None;
    let terminal = render(area.width, area.height, |frame| {
        hits = Some(render_workspace(frame, ws, chrome));
    });
    chrome.view.apply_hits(hits.expect("frame drawn"));
    terminal
}

/// Row `rect.y` of `rect`, trailing spaces trimmed.
fn hit_text(terminal: &Terminal<TestBackend>, rect: Rect) -> String {
    buffer_row_text(terminal, rect, rect.y)
}

/// 3.2b.2: a press on a menu bar title hits that title and opens its menu
/// with the popup's corner under the title's first cell.
#[test]
fn menu_bar_titles_hit_and_open_under_their_cell() {
    let ws = scripted(&["one"]);
    let mut chrome = Chrome::new(theme());
    let pane = ws.pane_for_terminal("one").expect("terminal pane");
    chrome.open_tab(pane, "");
    render_with_hits(&ws, &mut chrome, Rect::new(0, 0, 80, 20));

    let titles = chrome.view.menu_title_hit_areas.clone();
    assert_eq!(titles.len(), MenuBarMenu::ALL.len());
    for (index, rect) in &titles {
        let menu = MenuBarMenu::ALL[*index];
        assert_eq!(
            hit_test(&chrome.view, rect.x + 1, rect.y),
            Hit::MenuTitle(*index)
        );
        let press = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x + 1,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(
            route_mouse(&ws, &mut chrome, &press),
            MouseOutcome::Handled,
            "{menu:?}"
        );
        assert_eq!(chrome.mode, Mode::ContextMenu, "{menu:?}");
        let open = chrome.menu.take().expect("menu open");
        assert_eq!(open.kind, ContextMenuKind::MenuBar(menu));
        assert_eq!(open.anchor, (rect.x, rect.bottom()), "{menu:?}");
        chrome.mode = Mode::Terminal;
    }
    let (_, last) = titles.last().expect("a title");
    assert_eq!(
        hit_test(&chrome.view, last.right(), last.y),
        Hit::MenuBarEmpty
    );
}

#[test]
fn status_count_click_opens_the_sidebar_overlay() {
    let mut ws = scripted(&["alpha", "beta"]);
    ws.daemon_mut().set_roster(json!({
        "epoch": "e1",
        "seq": 1,
        "entries": [{
            "entry_id": "run:beta",
            "terminal": {"terminal_id": "beta", "backend": "native"},
            "attention": {"attention_id": "att-beta", "kind": "actionable"}
        }]
    }));
    ws.reconcile_subscribe_first()
        .expect("install attention roster");
    let alpha = ws.pane_for_terminal("alpha").expect("alpha pane");
    let beta = ws.pane_for_terminal("beta").expect("beta pane");
    let mut chrome = Chrome::new(theme());
    chrome.open_tab(alpha, "alpha");
    chrome.open_tab(beta, "beta");
    chrome.activate_tab(0);
    render_with_hits(&ws, &mut chrome, Rect::new(0, 0, 100, 20));

    let status = chrome.view.status_rect;
    let press = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: status.x + 2,
        row: status.y,
        modifiers: KeyModifiers::NONE,
    };
    assert_eq!(route_mouse(&ws, &mut chrome, &press), MouseOutcome::Handled);
    assert!(chrome.sidebar.overlay);
    assert_eq!(chrome.mode, Mode::Navigate);
}

#[test]
fn rendered_hits_match_drawn_cells() {
    // Twenty project cards overflow a 24-row screen's projects section, and
    // twelve tabs overflow a 72-column bar, so every scroll affordance is
    // drawn.
    let mut ws = Workspace::scripted();
    ws.daemon_mut().set_roster(json!({
        "epoch": "e1",
        "seq": 1,
        "entries": [{
            "entry_id": "run:term-alpha",
            "terminal": {"terminal_id": "term-alpha", "backend": "native"},
            "attention": {"attention_id": "att-1", "kind": "actionable"}
        }]
    }));
    ws.open_terminal("term-alpha", "native", "epoch")
        .expect("open term-alpha");
    for n in 2..=20 {
        ws.open_terminal(&format!("t{n:02}"), "native", "epoch")
            .expect("open scripted terminal");
    }
    // One project card per terminal: twenty cards overflow the section once
    // every project lists (only `term-alpha`'s is working).
    let ws = with_projects(ws);
    let mut chrome = chrome_for(&ws, "term-alpha");
    chrome.sidebar.all_projects = true;
    // Wide enough for the active row's title once the terminals
    // scrollbar lane takes a column.
    chrome.sidebar.width = 28;
    for n in 2..=12 {
        add_tab(&mut chrome, &format!("tab-{n:02}"));
    }
    chrome.activate_tab(chrome.tabs().tabs.len() - 1);
    let terminal = render_with_hits(&ws, &mut chrome, Rect::new(0, 0, 100, 24));
    let view = &chrome.view;

    assert!(
        view.tab_hit_areas.len() < chrome.tabs().tabs.len(),
        "tabs overflow"
    );
    for (index, rect) in &view.tab_hit_areas {
        let expected = tab_label(&ws, &chrome.tabs().tabs, *index);
        let text = hit_text(&terminal, *rect);
        let visible = text.trim().trim_start_matches("⍾ ");
        assert!(
            expected.starts_with(visible),
            "tab {index} at {rect:?}: {text:?}, expected prefix of {expected:?}"
        );
    }
    // Each edge counts the tabs hidden beyond it.
    assert!(
        view.tab_scroll_left_hit_area.is_some() || view.tab_scroll_right_hit_area.is_some(),
        "edge counts"
    );
    let before = view.tab_hit_areas.first().map_or(0, |(index, _)| *index);
    let after =
        chrome.tabs().tabs.len() - view.tab_hit_areas.last().map_or(0, |(index, _)| index + 1);
    if let Some(rect) = view.tab_scroll_left_hit_area {
        let text = hit_text(&terminal, rect).replace("⍾ ", "");
        assert_eq!(text.trim(), format!("‹ {before}"));
    }
    if let Some(rect) = view.tab_scroll_right_hit_area {
        let text = hit_text(&terminal, rect).replace("⍾ ", "");
        assert_eq!(text.trim(), format!("{after} ›"));
    }
    if let Some(rect) = view.new_tab_hit_area {
        assert_eq!(hit_text(&terminal, rect).trim(), "+");
    }

    // The divider is the bare drag lane: a hit area with no glyph.
    let divider_x = view.sidebar_divider_x.expect("sidebar divider");
    assert_eq!(
        cell(&terminal, divider_x, view.sidebar_rect.y).symbol(),
        " "
    );
    // Each section opens with its titled band.
    for section in SidebarSection::ALL {
        let rect = view.sidebar_section_rects[section.index()];
        assert!(rect.height > 0, "{section:?} drawn");
        let band = Rect::new(rect.x, rect.y, rect.width, 1);
        let text = hit_text(&terminal, band);
        assert!(
            text.starts_with(&format!(" {}", section.title())),
            "{section:?} band at {band:?}: {text:?}"
        );
    }
    assert!(!view.project_hit_areas.is_empty());
    assert!(view.project_hit_areas.len() < 20, "projects overflow");
    for (id, rect) in &view.project_hit_areas {
        let name = id.strip_prefix("proj-").expect("project id");
        let text = hit_text(&terminal, *rect);
        assert!(text.contains(name), "project {id} at {rect:?}: {text:?}");
    }
    let (entry, rect) = view.agent_hit_areas.first().expect("agent row");
    assert_eq!(entry, "run:term-alpha");
    let text = hit_text(&terminal, *rect);
    assert_eq!(text.trim_end(), " ⍾ term-alpha", "agent row at {rect:?}");
    // The cards and the bare terminal rows overflow their sections;
    // the one agent and machine row do not.
    assert_eq!(
        view.sidebar_scrollbar_hit_areas[SidebarSection::Machines.index()],
        None
    );
    for section in [SidebarSection::Projects, SidebarSection::Terminals] {
        let lane = view.sidebar_scrollbar_hit_areas[section.index()]
            .unwrap_or_else(|| panic!("{section:?} scrollbar"));
        // No track: only the thumb draws, one run of the lane's rows; a
        // one-row lane is all thumb.
        let thumb: Vec<u16> = (lane.y..lane.bottom())
            .filter(|&y| cell(&terminal, lane.x, y).symbol() == "▕")
            .collect();
        let (Some(top), Some(bottom)) = (thumb.first(), thumb.last()) else {
            panic!("{section:?} draws no thumb");
        };
        assert!(
            lane.height == 1 || thumb.len() < usize::from(lane.height),
            "{section:?}: {thumb:?}"
        );
        assert_eq!(
            usize::from(bottom - top + 1),
            thumb.len(),
            "{section:?}: {thumb:?}"
        );
    }
}

#[test]
fn rendered_settings_hits_match_drawn_rows() {
    let ws = scripted(&["term-alpha"]);
    let mut chrome = chrome_for(&ws, "term-alpha");
    chrome.mode = Mode::Settings;
    let area = Rect::new(0, 0, 100, 30);
    let terminal = render_with_hits(&ws, &mut chrome, area);
    let view = &chrome.view;

    let popup = centered_popup_rect(area, SETTINGS_POPUP_WIDTH, SETTINGS_POPUP_HEIGHT);
    assert_eq!(view.settings_dialog_area, popup);
    assert_eq!(view.settings_row_hit_areas.len(), SettingsRow::ALL.len());
    let labels = [
        "Appearance",
        "Theme",
        "Monochrome",
        "Mouse capture",
        "Pane scrollbars",
        "Pane gaps",
        "Confirm close",
        "Hide tab bar with one tab",
        "Sidebar width",
        "Sidebar side",
        "Sidebar pinned",
        "Right-click passthrough",
        "Agent sort",
        "Title scrolling",
    ];
    for (index, rect) in &view.settings_row_hit_areas {
        let text = hit_text(&terminal, *rect);
        assert!(text.contains(labels[*index]), "row {index}: {text:?}");
        assert_eq!(text.contains('▸'), *index == chrome.settings.selected);
    }
}

/// upstream's `groups()` fixture for the keybind-help filter tests.
fn groups() -> Vec<HelpGroup> {
    vec![
        (
            "workspaces / tabs",
            vec![
                help_entry("w", "workspace navigation"),
                help_entry("c", "new tab"),
            ],
        ),
        (
            "panes",
            vec![
                help_entry("v", "split vertical"),
                help_entry("x", "close pane"),
            ],
        ),
    ]
}

/// Plan 2.2: `open_pane_below` stacks the new slot under the focused one where
/// `open_pane` sets it beside; both open a first tab on an empty chrome.
#[test]
fn open_pane_below_stacks_the_new_slot_under_the_focused_one() {
    let ws = scripted(&["alpha", "beta", "gamma"]);
    let beta = ws.pane_for_terminal("beta").expect("beta pane");
    let gamma = ws.pane_for_terminal("gamma").expect("gamma pane");

    let mut chrome = chrome_for(&ws, "alpha");
    let beside = chrome.open_pane(beta, "beta");
    let below = chrome.open_pane_below(gamma, "gamma");
    assert_eq!(chrome.tabs().tabs.len(), 1);
    assert_eq!(
        chrome.focused_pane(),
        Some(gamma),
        "the new slot takes focus"
    );

    chrome.compute_view(&ws, Rect::new(0, 0, 100, 30));
    let rect_of = |slot: layout::PaneId| {
        chrome
            .view
            .pane_infos
            .iter()
            .find(|info| info.id == slot)
            .expect("slot drawn")
            .rect
    };
    let (beta_rect, gamma_rect) = (rect_of(beside), rect_of(below));
    assert_eq!(gamma_rect.x, beta_rect.x, "stacked slots share a column");
    assert_eq!(gamma_rect.width, beta_rect.width);
    assert!(
        gamma_rect.y >= beta_rect.y + beta_rect.height,
        "gamma sits under beta: {beta_rect:?} then {gamma_rect:?}"
    );

    let mut empty = Chrome::new(theme());
    empty.open_pane_below(beta, "beta");
    assert_eq!(empty.tabs().tabs.len(), 1);
    assert_eq!(empty.focused_pane(), Some(beta));
}

#[test]
fn status_and_sidebar_divider_match_the_tab_and_menu_fills_in_every_theme() {
    use gobby_client::theme::{contrast_ratio, ThemeKind, ThemeName, TEXT_CONTRAST};

    let ws = scripted(&["test"]);
    let mut chrome = chrome_for(&ws, "test");
    add_tab(&mut chrome, "logs");
    chrome.mode = Mode::Terminal;
    let area = Rect::new(0, 0, 80, 20);

    for side in [SidebarSide::Left, SidebarSide::Right] {
        chrome.sidebar.side = side;
        for kind in [ThemeKind::Dark, ThemeKind::Light] {
            for name in ThemeName::ALL {
                chrome.prefs.palette = name;
                chrome.set_theme(kind);
                chrome.compute_view(&ws, area);
                let terminal = render_full(&ws, &chrome, area);
                let inactive = tab_view(&ws, &chrome, area).tab_hit_areas[0];
                let inactive_fill = cell(&terminal, inactive.x + 1, inactive.y).bg;
                let status = chrome.view.status_rect;
                let divider_x = chrome.view.sidebar_divider_x.expect("pinned divider");
                let menu_fill = cell(&terminal, 0, chrome.view.menu_bar_rect.y).bg;
                let prefix = cell(&terminal, status.right() - 2, status.y);
                let (Color::Rgb(r, g, b), Color::Rgb(br, bg, bb)) = (prefix.fg, inactive_fill)
                else {
                    panic!("expected painted colors: {name:?} {kind:?}");
                };
                assert!(
                    contrast_ratio((r, g, b), (br, bg, bb)) >= TEXT_CONTRAST,
                    "status text contrast: {name:?} {kind:?}"
                );
                for x in status.x..status.right() {
                    assert_eq!(
                        cell(&terminal, x, status.y).bg,
                        inactive_fill,
                        "status: {name:?} {kind:?}, x={x}"
                    );
                }
                for y in chrome.view.sidebar_rect.y..chrome.view.sidebar_rect.bottom() {
                    assert_eq!(
                        cell(&terminal, divider_x, y).bg,
                        menu_fill,
                        "divider: {name:?} {kind:?} {side:?}, y={y}"
                    );
                }
            }
        }
    }
}

// The upstream parity case keeps its pinned identity above; this names the
// tab treatment directly: the active tab sits on the selection fill.
#[test]
fn tab_bar_raises_the_active_tab_in_every_theme() {
    let ws = scripted(&["test"]);
    let mut chrome = chrome_for(&ws, "test");
    add_tab(&mut chrome, "logs");
    chrome.mode = Mode::Terminal;

    let area = Rect::new(0, 0, 80, 20);
    chrome.compute_view(&ws, area);
    let terminal = render_full(&ws, &chrome, area);
    let active = tab_view(&ws, &chrome, area).tab_hit_areas[1];
    let style = cell(&terminal, active.x + 1, active.y).style();

    // A fill in Dark and under System alike, where the host's own ground
    // would read as a hole in the bar; System draws its own cell's fill.
    assert_eq!(style.fg, Some(palette().selection_ink.text));
    assert_eq!(style.bg, Some(palette().selection));
    assert!(style.add_modifier.contains(Modifier::BOLD));

    chrome.prefs.theme = "system".to_string();
    chrome.set_theme(gobby_client::theme::ThemeKind::Dark);
    let terminal = render_full(&ws, &chrome, area);
    let style = cell(&terminal, active.x + 1, active.y).style();
    assert_eq!(style.fg, Some(chrome.palette.selection_ink.text));
    assert_eq!(style.bg, Some(chrome.palette.selection));
    assert_ne!(
        chrome.palette.selection,
        palette().selection,
        "System's own cell"
    );

    // The pane body starts right under the tab row: no rule between them.
    assert_eq!(chrome.view.terminal_area.y, active.y + 1);
}

// No gap row separates the menu bar from the chrome under it: the bar's own
// fill steps off the band, so the next row starts the sidebar and tab bar.
#[test]
fn the_menu_bar_sits_flush_on_the_row_below() {
    let ws = scripted(&["test"]);
    let mut chrome = chrome_for(&ws, "test");
    chrome.compute_view(&ws, Rect::new(0, 0, 80, 20));
    let below = chrome.view.menu_bar_rect.bottom();
    assert_eq!(below, 1);
    assert!(
        chrome.view.sidebar_rect.y == below
            || chrome.view.tab_bar_rect.is_some_and(|bar| bar.y == below),
        "the row under the menu bar starts the chrome"
    );
}
