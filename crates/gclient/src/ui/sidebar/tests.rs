use super::*;
use crate::app::Workspace;
use crate::daemon::{Checkout, ProjectRow, SidebarRows, SourceStatus, WorktreeRow};
use crate::theme::ThemeKind;
use ratatui::backend::TestBackend;
use ratatui::style::Modifier;
use ratatui::Terminal;
use serde_json::json;

/// Two projects, `alpha` (focused, on `main`, one worktree) and `beta`,
/// plus one attention entry on `term-alpha` and a bare `term-beta`.
fn scripted_workspace() -> Workspace {
    let mut ws = Workspace::scripted();
    ws.set_local_machine("local");
    let project = |id: &str, name: &str| ProjectRow {
        id: id.to_string(),
        name: name.to_string(),
        display_name: name.to_string(),
        checkout: Some(Checkout {
            machine_id: "local".to_string(),
            root_path: format!("/repos/{name}"),
        }),
        ..ProjectRow::default()
    };
    ws.daemon_mut().set_sidebar_rows(SidebarRows {
        projects: vec![project("proj-alpha", "alpha"), project("proj-beta", "beta")],
        statuses: [(
            "proj-alpha".to_string(),
            SourceStatus {
                current_branch: Some("main".to_string()),
                ahead: Some(2),
                behind: Some(1),
                ..SourceStatus::default()
            },
        )]
        .into_iter()
        .collect(),
        worktrees: vec![WorktreeRow {
            id: "wt-1".to_string(),
            project_id: "proj-alpha".to_string(),
            task_id: Some("#123".to_string()),
            branch_name: Some("worktree/feature".to_string()),
            worktree_path: "/repos/alpha/.worktrees/feature".to_string(),
            status: "active".to_string(),
            workspace_role: "task".to_string(),
            ..WorktreeRow::default()
        }],
        ..SidebarRows::default()
    });
    ws.daemon_mut().set_roster(json!({
        "epoch": "e1",
        "seq": 1,
        "entries": [{
            "entry_id": "run:term-alpha",
            "session_id": "sess-alpha",
            "provider": "codex",
            "model": "gpt-6-sol",
            "terminal": {"terminal_id": "term-alpha", "backend": "native"},
            "attention": {"attention_id": "att-1", "kind": "actionable", "fingerprint": "fp-1"}
        }]
    }));
    ws.select_project("proj-alpha");
    ws.reconcile_subscribe_first().unwrap();
    let alpha = ws.open_terminal("term-alpha", "native", "epoch").unwrap();
    ws.pane_mut(alpha).label = None;
    ws.open_terminal("term-beta", "native", "epoch").unwrap();
    ws
}

fn screen(terminal: &Terminal<TestBackend>) -> String {
    let buffer = terminal.backend().buffer();
    let width = usize::from(buffer.area.width);
    let cells: Vec<String> = buffer
        .content()
        .iter()
        .map(|c| c.symbol().to_string())
        .collect();
    cells
        .chunks(width)
        .map(|row| row.concat())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn navigator_draws_the_safe_terminal_and_attention_names() {
    let mut ws = scripted_workspace();
    let pane = ws.pane_for_terminal("term-alpha").unwrap();
    ws.pane_mut(pane).label = Some("Review\t\u{202e}\u{1b}notes".into());
    ws.reconcile_subscribe_first().unwrap();
    let chrome = current_project_chrome();
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    terminal
        .draw(|frame| crate::ui::navigator::render_navigator(frame, frame.area(), &ws, &chrome))
        .unwrap();

    let text = screen(&terminal);
    assert_eq!(text.matches("Review notes").count(), 3, "{text}");
}

#[test]
fn seat_sidebar_renders_live_claim_from_roster_without_run_task_binding() {
    let mut ws = scripted_workspace();
    ws.daemon_mut().set_roster(json!({
        "epoch": "e1",
        "seq": 2,
        "entries": [{
            "entry_id": "run:term-alpha",
            "run_id": "seat-run",
            "session_id": "seat-session",
            "project_id": "proj-alpha",
            "machine_id": "local",
            "provider": "codex",
            "definition": "Architect",
            "lifecycle_status": "active",
            "terminal": {"terminal_id": "term-alpha", "backend": "native"},
            "task": {"id": "live-task", "ref": "#24638", "title": "Live claim label"}
        }]
    }));
    ws.reconcile_subscribe_first().unwrap();
    let chrome = current_project_chrome();
    let rows = agents::agent_rows(&ws, &chrome);
    let row = rows.iter().find(|row| row.id == "run:term-alpha").unwrap();
    assert_eq!(row.task, Some(("#24638".into(), "Live claim label".into())));
    let mut terminal = Terminal::new(TestBackend::new(70, 40)).unwrap();
    terminal
        .draw(|frame| {
            render_sidebar(frame, frame.area(), &ws, &chrome);
        })
        .unwrap();
    let text = screen(&terminal);
    assert!(text.contains("Task 24638: Live claim label"), "{text}");
    assert!(!text.contains("No assigned task"), "{text}");
}

fn rgb(color: ratatui::style::Color) -> (u8, u8, u8) {
    match color {
        ratatui::style::Color::Rgb(r, g, b) => (r, g, b),
        other => panic!("not a palette colour: {other:?}"),
    }
}

fn current_project_chrome() -> Chrome {
    let mut chrome = Chrome::dark();
    chrome.sidebar.all_projects = false;
    chrome.sidebar.all_sessions = false;
    chrome
}

#[test]
fn agents_tree_rules_continue_through_multiline_rows_and_scroll() {
    let agent = |id: &str, nested: bool, last_child: bool, ancestors: Vec<bool>| SidebarRow {
        id: id.to_owned(),
        definition: id.to_owned(),
        kind: RowKind::Agent,
        model_slug: "codex".to_owned(),
        nested,
        last_child,
        ancestor_branches: ancestors,
        has_children: id == "parent" || id == "first",
        ..SidebarRow::default()
    };
    let group = |name: &str| SidebarRow {
        id: format!("group:{name}"),
        label: name.to_owned(),
        kind: RowKind::Group,
        ..SidebarRow::default()
    };
    let rows = [
        group("gobby"),
        agent("parent", false, false, vec![]),
        agent("first", true, false, vec![]),
        agent("grandchild", true, true, vec![true]),
        agent("last", true, true, vec![]),
        group("game-goblins"),
        agent("other", false, false, vec![]),
    ];
    for (scroll, height, child_y) in [(0, 20, 5), (1, 15, 4), (2, 11, 1)] {
        let mut chrome = Chrome::dark();
        chrome.sidebar.set_scroll(SidebarSection::Agents, scroll);
        let mut terminal = Terminal::new(TestBackend::new(32, height)).unwrap();
        let mut hits = SidebarHits::default();
        terminal
            .draw(|frame| {
                render_section_rows(
                    frame,
                    frame.area(),
                    SidebarSection::Agents,
                    &rows,
                    &chrome,
                    &mut hits,
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        if scroll < 2 {
            for y in child_y - 2..child_y {
                assert_eq!(buffer[(1, y)].symbol(), "│", "parent to first child");
                assert_eq!(buffer[(1, y)].fg, chrome.palette.overlay0);
            }
        }
        for y in child_y + 1..child_y + 3 {
            assert_eq!(buffer[(4, y)].symbol(), "│", "parent to grandchild");
            assert_eq!(buffer[(4, y)].fg, chrome.palette.overlay0);
        }
        for (offset, glyph) in [
            (0, "├"),
            (1, "│"),
            (2, "│"),
            (3, "│"),
            (4, "│"),
            (5, "│"),
            (6, "└"),
            (7, " "),
            (8, " "),
        ] {
            assert_eq!(
                buffer[(1, child_y + offset)].symbol(),
                glyph,
                "scroll {scroll}, offset {offset}"
            );
        }
        assert_eq!(buffer[(4, child_y + 3)].symbol(), "└");
        assert_eq!(buffer[(4, child_y + 4)].symbol(), " ");
        assert_eq!(buffer[(1, child_y + 1)].fg, chrome.palette.overlay0);
        assert_eq!(hits.agents[if scroll == 0 { 1 } else { 0 }].1.height, 3);
        if scroll == 0 {
            assert_eq!(buffer[(1, 14)].symbol(), "g", "next project heading");
            assert_eq!(
                buffer[(1, 16)].symbol(),
                " ",
                "next project has no ancestor rule"
            );
        }
    }
}

#[test]
fn a_right_sidebar_keeps_its_edge_column_first() {
    // On the right the edge faces the panes, so the sections start one
    // column in and run to the sidebar's last column.
    let layout = sidebar_layout(Rect::new(54, 0, 26, 40), SidebarSide::Right, 1, 1, 2);
    assert_eq!(layout.sections[0], Rect::new(55, 0, 25, 3));
    assert_eq!(layout.sections[3], Rect::new(55, 23, 25, 17));
}

#[test]
fn layout_gives_the_top_half_to_machines_and_projects_at_most() {
    let area = Rect::new(0, 0, 26, 40);
    // One machine, one card: each takes its band, its row and the blank
    // row under it. With no bare terminal the Terminals section is gone,
    // heading and all, and the agents take the rest of the column.
    let layout = sidebar_layout(area, SidebarSide::Left, 1, 1, 0);
    assert_eq!(
        layout.sections,
        [
            Rect::new(0, 0, 25, 3),
            Rect::new(0, 3, 25, 3),
            Rect::new(0, 6, 25, 34),
            Rect::new(0, 40, 25, 0),
        ]
    );
    // A bare terminal splits the rest in half, however few the agents.
    let layout = sidebar_layout(area, SidebarSide::Left, 1, 1, 2);
    assert_eq!(layout.sections[2], Rect::new(0, 6, 25, 17));
    assert_eq!(layout.sections[3], Rect::new(0, 23, 25, 17));
    // The machines stop at four rows; the cards at the top half, their
    // blank row charged inside it. An odd row left over goes to the agents.
    let layout = sidebar_layout(area, SidebarSide::Left, 9, 1, 2);
    assert_eq!(layout.sections[0].height, 1 + MACHINES_MAX_ROWS + 1);
    assert_eq!(layout.sections[1], Rect::new(0, 6, 25, 3));
    assert_eq!(layout.sections[2], Rect::new(0, 9, 25, 16));
    assert_eq!(layout.sections[3], Rect::new(0, 25, 25, 15));
    let layout = sidebar_layout(area, SidebarSide::Left, 1, 30, 0);
    assert_eq!(layout.sections[0].height, 3);
    assert_eq!(layout.sections[1], Rect::new(0, 3, 25, 17));
    assert_eq!(layout.sections[2], Rect::new(0, 20, 25, 20));
    assert_eq!(layout.sections[3].height, 0);
    // Two rows hold the machines band and the agents band, terminals or
    // not; one row the agents band alone; three rows the terminals band as
    // well when there is a terminal, the agents both rows otherwise.
    // Nothing fits a one-column area.
    let heights = |rows: u16, terminal_rows: u16| {
        sidebar_layout(
            Rect::new(0, 0, 26, rows),
            SidebarSide::Left,
            1,
            1,
            terminal_rows,
        )
        .sections
        .map(|rect| rect.height)
    };
    assert_eq!(heights(2, 0), [1, 0, 1, 0]);
    assert_eq!(heights(2, 2), [1, 0, 1, 0]);
    assert_eq!(heights(1, 0), [0, 0, 1, 0]);
    assert_eq!(heights(3, 0), [1, 0, 2, 0]);
    assert_eq!(heights(3, 2), [1, 0, 1, 1]);
    assert_eq!(
        sidebar_layout(Rect::new(0, 0, 1, 40), SidebarSide::Left, 1, 1, 0),
        SidebarLayout::default()
    );
    // `section_rects` counts the workspace's rows into the same layout: one
    // machine, one card, one three-line agent and one two-line bare terminal.
    let ws = scripted_workspace();
    assert_eq!(
        section_rects(&ws, &current_project_chrome(), area),
        sidebar_layout(area, SidebarSide::Left, 1, 1, 2).sections
    );
}

#[test]
fn pinned_heights_hold_and_the_last_visible_section_absorbs_the_rest() {
    let area = Rect::new(0, 0, 26, 40);
    // Derived for one machine, one card and two terminal rows: [3, 3, 17, 17].
    // Machines pinned to 12 hold; Terminals, last and visible, takes the rest.
    let layout = sidebar_layout_pinned(area, SidebarSide::Left, 1, 1, 2, [12, 0, 0, 0]);
    assert_eq!(layout.sections.map(|rect| rect.height), [12, 3, 17, 8]);
    assert_eq!(
        layout.sections[1].y, 12,
        "the cards start under the machines"
    );
    assert_eq!(layout.sections[3], Rect::new(0, 32, 25, 8));
}

#[test]
fn a_pin_below_the_minimum_clamps_up_to_it() {
    let area = Rect::new(0, 0, 26, 40);
    // Agents pinned to one row land at their minimum: a band, one three-line
    // row and a gap. The bottom section gives up nothing to them; it absorbs.
    let layout = sidebar_layout_pinned(area, SidebarSide::Left, 1, 1, 2, [0, 0, 1, 0]);
    assert_eq!(
        section_min_rows(SidebarSection::Agents),
        5,
        "band, three lines, gap"
    );
    assert_eq!(layout.sections.map(|rect| rect.height), [3, 3, 5, 29]);
}

#[test]
fn pins_never_outgrow_a_short_window() {
    let area = Rect::new(0, 0, 26, 12);
    // Machines pinned past the window: its neighbours keep their minimums and
    // the bottom section takes what is left, so the column fills exactly.
    let layout = sidebar_layout_pinned(area, SidebarSide::Left, 1, 1, 2, [9, 0, 0, 0]);
    assert_eq!(layout.sections.map(|rect| rect.height), [3, 3, 5, 1]);
    assert!(layout.sections.iter().all(|rect| rect.bottom() <= 12));
}

#[test]
fn without_pins_the_layout_is_the_derived_one() {
    let area = Rect::new(0, 0, 26, 40);
    for (machines, projects, terminals) in [(1, 1, 0), (1, 1, 2), (9, 1, 2), (1, 30, 0)] {
        assert_eq!(
            sidebar_layout_pinned(
                area,
                SidebarSide::Left,
                machines,
                projects,
                terminals,
                [0; 4]
            )
            .sections,
            sidebar_layout(area, SidebarSide::Left, machines, projects, terminals).sections,
        );
    }
}

#[test]
fn each_label_band_above_a_visible_section_is_a_resize_handle() {
    let ws = scripted_workspace();
    let chrome = current_project_chrome();
    let area = Rect::new(0, 0, 26, 40);
    let mut terminal = Terminal::new(TestBackend::new(26, 40)).unwrap();
    let mut hits = SidebarHits::default();
    terminal
        .draw(|frame| hits = render_sidebar(frame, area, &ws, &chrome))
        .unwrap();
    // A band is its section's top edge: the Projects, Agents and Terminals
    // bands each trade with the section above. Machines has none above it.
    assert_eq!(
        hits.dividers,
        [
            Some(Rect::new(0, 3, 25, 1)),
            Some(Rect::new(0, 6, 25, 1)),
            Some(Rect::new(0, 23, 25, 1)),
        ]
    );
}

#[test]
fn expanded_sidebar_draws_the_bands_and_records_the_hits() {
    let ws = scripted_workspace();
    let chrome = current_project_chrome();
    let area = Rect::new(0, 0, 26, 40);
    let mut terminal = Terminal::new(TestBackend::new(26, 40)).unwrap();
    let mut hits = SidebarHits::default();
    terminal
        .draw(|frame| hits = render_sidebar(frame, area, &ws, &chrome))
        .unwrap();
    let text = screen(&terminal);
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    let blank = |line: &str| line.is_empty();
    // The machines band opens the column.
    assert_eq!(lines[0], " Machines");
    // The hub row carries its blocked agent's state and its name, no mark.
    assert!(lines[1].starts_with(" ⍾1 "), "{:?}", lines[1]);
    assert!(!lines[1].contains('·'), "{:?}", lines[1]);
    // A blank row above the projects and agents bands.
    assert!(blank(lines[2]), "{:?}", lines[2]);
    // View › Sidebar holds the filters. The Agents heading shows its sort.
    assert_eq!(lines[3], " Projects");
    // `working` lists only alpha, folded, on one line with its counts.
    // The needs-you count takes the branch detail's room on this narrow row.
    assert_eq!(lines[4], " ⍾1 alpha (main ↑2 ↓1)  ▸");
    assert!(!text.contains("beta (~)"), "{text}");
    assert!(!text.contains("feature"), "{text}");
    assert!(blank(lines[5]), "{:?}", lines[5]);
    assert_eq!(lines[6], " Agents [Tab order]");
    assert_eq!(lines[7], " ⍾ default");
    assert_eq!(lines[8], "   codex/gpt-6-sol");
    assert!(blank(lines[9]), "{:?}", lines[9]);
    assert!(blank(lines[22]), "{:?}", lines[22]);
    assert_eq!(lines[23], " Terminals");
    assert_eq!(lines[24], "   term-beta      gclient");
    assert!(blank(lines[25]), "{:?}", lines[25]);
    // No footer: the terminals run to the last row.
    assert!(blank(lines[39]), "{:?}", lines[39]);
    // The edge column is the bare drag lane: no row writes into it.
    for line in text.lines() {
        assert_eq!(line.chars().nth(25), Some(' '), "{line:?}");
    }

    assert_eq!(hits.machines.len(), 1, "{:?}", hits.machines);
    assert_eq!(hits.machines[0].1, Rect::new(0, 1, 25, 1));
    assert_eq!(
        hits.projects,
        vec![("proj-alpha".to_string(), Rect::new(0, 4, 25, 1))]
    );
    assert!(hits.worktrees.is_empty(), "{:?}", hits.worktrees);
    assert_eq!(
        hits.group_toggles,
        vec![("proj-alpha".to_string(), Rect::new(24, 4, 1, 1))]
    );
    assert_eq!(
        hits.agents,
        vec![
            ("run:term-alpha".to_string(), Rect::new(0, 7, 25, 3)),
            ("terminal:term-beta".to_string(), Rect::new(0, 24, 25, 2)),
        ]
    );
    assert_eq!(hits.scrollbars, [None; 4]);
}

#[test]
fn section_headings_sit_on_the_header_fill_in_its_ink() {
    // Every heading row is full width on the theme's header fill, its title
    // bold subtext0, or text where subtext0 falls under AA there (the
    // theme-mapping board, #23416).
    let ws = scripted_workspace();
    for kind in [ThemeKind::Dark, ThemeKind::Light] {
        let mut chrome = current_project_chrome();
        chrome.set_theme(kind);
        let p = chrome.palette;
        let mut terminal = Terminal::new(TestBackend::new(26, 40)).unwrap();
        terminal
            .draw(|frame| {
                render_sidebar(frame, Rect::new(0, 0, 26, 40), &ws, &chrome);
            })
            .unwrap();
        let title_ink = p.band_ink.ink(p.subtext0);
        let ratio = crate::theme::contrast_ratio(rgb(title_ink), rgb(p.band));
        assert!(ratio >= 4.5, "{kind:?} heading title contrast {ratio:.2}");
        let cells = terminal.backend().buffer();
        for (y, title) in [
            (0, "Machines"),
            (3, "Projects"),
            (6, "Agents"),
            (23, "Terminals"),
        ] {
            for x in 0..25 {
                assert_eq!(cells[(x, y)].bg, p.band, "{kind:?} {title} x={x}");
            }
            for x in 1..=title.len() as u16 {
                let cell = &cells[(x, y)];
                assert_eq!(cell.fg, title_ink, "{kind:?} {title} x={x}");
                assert!(cell.modifier.contains(Modifier::BOLD), "{kind:?} {title}");
            }
        }
    }
}

#[test]
fn missing_local_machine_does_not_hide_agents_or_draw_a_phantom_machine() {
    let mut ws = scripted_workspace();
    ws.set_local_machine("");
    let chrome = current_project_chrome();

    assert!(machine_rows(&ws, &chrome).is_empty());
    assert_eq!(agent_rows(&ws, &chrome).len(), 1);
    assert_eq!(terminal_rows(&ws, &chrome).len(), 1);
}

#[test]
fn bare_terminal_titles_stay_still_while_agents_ticker() {
    let mut ws = scripted_workspace();
    let pane = ws
        .pane_for_terminal("term-beta")
        .expect("bare terminal pane");
    ws.pane_mut(pane).label = Some("a-bare-terminal-title-longer-than-the-sidebar".to_owned());
    let mut chrome = current_project_chrome();
    let draw_row = |chrome: &Chrome| {
        let mut terminal = Terminal::new(TestBackend::new(26, 40)).unwrap();
        terminal
            .draw(|frame| {
                render_sidebar(frame, Rect::new(0, 0, 26, 40), &ws, chrome);
            })
            .unwrap();
        screen(&terminal).lines().nth(24).unwrap().to_owned()
    };
    let first = draw_row(&chrome);
    chrome.ticker =
        (crate::ui::sidebar_rows::TICKER_PAUSE + 2) * crate::ui::sidebar_rows::TICKER_STEP;
    assert_eq!(draw_row(&chrome), first);
}

#[test]
fn wider_sidebar_shows_the_expanded_card() {
    let ws = scripted_workspace();
    let mut chrome = current_project_chrome();
    chrome.sidebar.toggle_group("proj-alpha");
    let area = Rect::new(0, 0, 31, 40);
    let mut terminal = Terminal::new(TestBackend::new(31, 40)).unwrap();
    let mut hits = SidebarHits::default();
    terminal
        .draw(|frame| hits = render_sidebar(frame, area, &ws, &chrome))
        .unwrap();
    let text = screen(&terminal);
    let lines: Vec<&str> = text.lines().collect();
    // No agent runs in the worktree, so it draws no state glyph.
    assert_eq!(lines[5], "   └─   feature · #123         ");
    assert_eq!(lines[7], " Agents [Tab order]            ");
    assert_eq!(
        hits.worktrees,
        vec![("wt-1".to_string(), Rect::new(0, 5, 30, 1))]
    );
    assert_eq!(
        hits.group_toggles,
        vec![("proj-alpha".to_string(), Rect::new(29, 4, 1, 1))]
    );
}

#[test]
fn list_scroll_clamps_to_the_last_page() {
    let metrics = list_metrics(10, 4, 99);
    assert_eq!(metrics.max_offset_from_bottom, 6);
    assert_eq!(metrics.offset_from_bottom, 0);
    assert_eq!(metrics.viewport_rows, 4);
    assert!(!should_show_scrollbar(list_metrics(3, 4, 0)));
}

#[test]
fn full_multiline_agent_message_scrolls_across_one_rendered_line() {
    use crate::ui::sidebar_rows::{TICKER_PAUSE, TICKER_STEP};

    let mut chrome = current_project_chrome();
    let row = SidebarRow {
        id: "assistant-message".into(),
        definition: "Synthetic".into(),
        kind: RowKind::Agent,
        status_line: Some(format!(
            "Start\r\nnext\nblock{} finished",
            " testing".repeat(80)
        )),
        ..SidebarRow::default()
    };
    let area = Rect::new(0, 0, 30, 5);
    let draw = |chrome: &Chrome| {
        let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
        terminal
            .draw(|frame| {
                render_section_rows(
                    frame,
                    area,
                    SidebarSection::Agents,
                    std::slice::from_ref(&row),
                    chrome,
                    &mut SidebarHits::default(),
                );
            })
            .unwrap();
        screen(&terminal)
    };
    let at_start = draw(&chrome);
    let status_width = "Start next block finished".len() + " testing".len() * 80;
    let status_budget = usize::from(area.width) - 3;
    chrome.ticker = (TICKER_PAUSE + (status_width - status_budget) as u64) * TICKER_STEP;
    let at_end = draw(&chrome);
    assert!(at_start.contains("Start next block"), "{at_start}");
    assert!(at_end.contains("testing finished"), "{at_end}");
}

/// Every drawn cell of an agent's quiet lines (its status line, the
/// model) and of a selected project's accent name meets AA against the fill
/// it actually sits on: the ground or the selection fill, which the active
/// and the selected row share. Each theme Dark and Light offer, in colour
/// and in monochrome.
#[test]
fn agent_quiet_lines_meet_aa_on_every_row_fill() {
    use crate::theme::{contrast_ratio, ThemeKind, ThemeName};
    use ratatui::style::Color;

    let rgb = |color: Color, ground: Color| match (color, ground) {
        (Color::Rgb(r, g, b), _) | (Color::Reset, Color::Rgb(r, g, b)) => (r, g, b),
        other => panic!("not a palette colour: {other:?}"),
    };
    let row = |id: &str, active: bool, selected: bool| SidebarRow {
        id: id.into(),
        definition: "Codex".into(),
        model_slug: "gpt-6-sol".into(),
        kind: RowKind::Agent,
        active,
        selected,
        status_line: Some("Reviewing the ticker".into()),
        ..SidebarRow::default()
    };
    let rows = [
        row("plain", false, false),
        row("active", true, false),
        row("selected", false, true),
        SidebarRow {
            id: "proj-site".into(),
            label: "gobby-site".into(),
            kind: RowKind::Project,
            selected: true,
            ..SidebarRow::default()
        },
    ];
    let mut chromes = Vec::new();
    for kind in [ThemeKind::Dark, ThemeKind::Light] {
        for name in ThemeName::ALL
            .into_iter()
            .filter(|name| name.offered(kind, false))
        {
            for monochrome in [false, true] {
                let mut chrome = current_project_chrome();
                chrome.prefs.palette = name;
                chrome.prefs.monochrome = monochrome;
                chrome.set_theme(kind);
                chromes.push(chrome);
            }
        }
    }
    for chrome in chromes {
        let p = &chrome.palette;
        let case = format!("{:?} {:?}", chrome.theme.name, chrome.theme.kind);
        let area = Rect::new(0, 0, 26, 12);
        let mut terminal = Terminal::new(TestBackend::new(26, 12)).unwrap();
        let mut hits = SidebarHits::default();
        terminal
            .draw(|frame| {
                render_section_rows(
                    frame,
                    area,
                    SidebarSection::Agents,
                    &rows,
                    &chrome,
                    &mut hits,
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let text = screen(&terminal);
        let mut checked = [0usize; 3];
        for (y, line) in text.lines().enumerate() {
            let quiet = line.trim();
            if quiet != "Reviewing the ticker" && quiet != "gpt-6-sol" {
                continue;
            }
            let row_y = u16::try_from(y).unwrap();
            let fill = hits
                .agents
                .iter()
                .position(|(_, rect)| (rect.y..rect.bottom()).contains(&row_y))
                .expect("a quiet line belongs to a row");
            for x in 0..area.width {
                let cell = &buffer[(x, row_y)];
                if cell.symbol().trim().is_empty() {
                    continue;
                }
                let ratio = contrast_ratio(rgb(cell.fg, p.panel_bg), rgb(cell.bg, p.panel_bg));
                assert!(
                    ratio >= 4.5,
                    "{case} {} row {quiet:?}: {ratio:.2}:1",
                    rows[fill].id,
                );
                let on_selection = fill > 0;
                assert_eq!(
                    cell.bg == p.selection,
                    on_selection,
                    "{case} {}",
                    rows[fill].id
                );
            }
            checked[fill] += 1;
        }
        assert_eq!(
            checked,
            [2, 2, 2],
            "{case}: both quiet lines of every row drawn"
        );

        let (_, project) = hits.projects[0];
        let name = text
            .lines()
            .nth(usize::from(project.y))
            .and_then(|line| line.find("gobby-site").map(|at| line[..at].chars().count()))
            .map(|x| u16::try_from(x).unwrap())
            .expect("project name drawn");
        for x in name..name + 10 {
            let cell = &buffer[(x, project.y)];
            assert_eq!(cell.bg, p.selection, "{case} project x={x}");
            let ratio = contrast_ratio(rgb(cell.fg, p.panel_bg), rgb(cell.bg, p.panel_bg));
            assert!(ratio >= 4.5, "{case} selected project name: {ratio:.2}:1");
        }
    }
}
