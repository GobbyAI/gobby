use super::*;
use crate::app::sidebar_model::AgentEntry;
use crate::app::Workspace;
use crate::daemon::{Checkout, ProjectRow, SessionRow, SidebarRows, SourceStatus, WorktreeRow};
use crate::theme::{Theme, ThemeKind};
use crate::ui::sidebar::agent_rows;
use ratatui::style::Color;
use serde_json::json;

fn scripted_workspace() -> Workspace {
    let mut ws = Workspace::scripted();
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
            "terminal": {"terminal_id": "term-alpha", "backend": "native"},
            "attention": {"attention_id": "att-1", "kind": "actionable", "fingerprint": "fp-1"}
        }]
    }));
    ws.select_project("proj-alpha");
    ws.reconcile_subscribe_first().unwrap();
    ws.open_terminal("term-alpha", "native", "epoch").unwrap();
    ws.open_terminal("term-beta", "native", "epoch").unwrap();
    ws
}

#[test]
fn branchless_worktree_names_its_checkout_while_home_project_keeps_tilde() {
    let mut ws = Workspace::scripted();
    ws.daemon_mut().set_sidebar_rows(SidebarRows {
        projects: vec![ProjectRow {
            id: "personal".into(),
            name: "Personal".into(),
            display_name: "Personal".into(),
            checkout: Some(Checkout {
                machine_id: "local".into(),
                root_path: "/Users/josh".into(),
            }),
            ..ProjectRow::default()
        }],
        worktrees: vec![WorktreeRow {
            id: "scratch".into(),
            project_id: "personal".into(),
            worktree_path: "/private/tmp/gate10-24270/".into(),
            ..WorktreeRow::default()
        }],
        ..SidebarRows::default()
    });
    ws.select_project("personal");
    ws.reconcile_subscribe_first().unwrap();
    let mut chrome = Chrome::dark();
    chrome.sidebar.toggle_group("personal");
    let rows = project_rows(&ws, &chrome);
    assert_eq!(rows[0].branch.as_deref(), Some("~"));
    assert_eq!(rows[1].id, "scratch");
    assert_eq!(rows[1].label, "gate10-24270 (detached)");
}

fn line_text(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

#[test]
fn project_rows_list_the_current_project_and_expand_one_card() {
    let ws = scripted_workspace();
    let mut chrome = Chrome::dark();
    chrome.sidebar.all_projects = false;
    // Current-project scope lists only focused alpha, folded with its toggle.
    let rows = project_rows(&ws, &chrome);
    let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(ids, ["proj-alpha"]);
    assert_eq!(rows[0].kind, RowKind::Project);
    assert_eq!(rows[0].branch.as_deref(), Some("main"));
    assert_eq!((rows[0].ahead, rows[0].behind), (2, 1));
    assert_eq!(rows[0].group, Some(false));
    assert!(rows[0].active && rows[0].selected);

    chrome.sidebar.all_projects = true;
    chrome.sidebar.selected = 1;
    chrome.sidebar.toggle_group("proj-alpha");
    let rows = project_rows(&ws, &chrome);
    let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(ids, ["proj-alpha", "wt-1", "proj-beta"]);
    assert_eq!(rows[0].group, Some(true));
    assert_eq!(rows[1].kind, RowKind::Worktree);
    assert_eq!(rows[1].label, "feature");
    assert_eq!(rows[1].detail, "#123");
    assert!(rows[1].nested && rows[1].last_child && rows[1].selected);
    assert_eq!(rows[2].branch.as_deref(), Some("~"));
    assert_eq!(rows[2].group, None);
    assert!(!rows[2].active);

    // The saved order leads; a second toggle folds the card again.
    chrome.sidebar.project_order = vec!["proj-beta".to_string()];
    chrome.sidebar.toggle_group("proj-alpha");
    let rows = project_rows(&ws, &chrome);
    let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(ids, ["proj-beta", "proj-alpha"]);
    assert_eq!(rows[1].group, Some(false));
    assert_eq!(
        displayed_project_ids(&ws, &chrome),
        ["proj-beta", "proj-alpha"]
    );
}

#[test]
fn project_scope_defaults_to_all_and_can_show_only_the_current_project() {
    let ws = scripted_workspace();
    let mut chrome = Chrome::dark();
    assert_eq!(
        displayed_project_ids(&ws, &chrome),
        ["proj-alpha", "proj-beta"]
    );
    chrome.sidebar.all_projects = false;
    assert_eq!(displayed_project_ids(&ws, &chrome), ["proj-alpha"]);
}

#[test]
fn agent_project_headings_follow_grouping_and_current_project_scope() {
    let ws = scripted_workspace();
    let mut chrome = Chrome::dark();
    let ids = |chrome: &Chrome| {
        agent_rows(&ws, chrome)
            .into_iter()
            .map(|row| row.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&chrome), ["group:proj-alpha", "run:term-alpha"]);
    chrome.sidebar.all_sessions = false;
    assert_eq!(ids(&chrome), ["run:term-alpha"]);
    chrome.sidebar.all_sessions = true;
    chrome.sidebar.all_projects = false;
    assert_eq!(ids(&chrome), ["run:term-alpha"]);
}

#[test]
fn agent_and_terminal_rows_are_separate() {
    let mut ws = scripted_workspace();
    let beta = ws.pane_for_terminal("term-beta").unwrap();
    ws.pane_mut(beta).cwd = Some("/srv/app".into());
    let mut chrome = Chrome::dark();
    chrome.sidebar.all_sessions = false;
    let rows = agent_rows(&ws, &chrome);
    let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(ids, ["run:term-alpha"]);
    assert_eq!(rows[0].label, "term-alpha");
    assert_eq!(rows[0].kind, RowKind::Agent);
    assert_eq!(rows[0].state, RowState::Attention);
    assert_eq!(rows[0].height(), 3);
    assert_eq!(rows[0].task, None);
    let terminals = crate::ui::sidebar::terminal_rows(&ws, &chrome);
    assert_eq!(terminals.len(), 1);
    assert_eq!(terminals[0].id, "terminal:term-beta");
    assert_eq!(terminals[0].label, "term-beta");
    assert_eq!(terminals[0].kind, RowKind::Terminal);
    assert_eq!(terminals[0].detail, "/srv/app");
    assert_eq!(terminals[0].address, "gclient");
    assert_eq!(terminals[0].height(), 2);
    assert!(!terminals[0].nested);
}

/// Pane output is not a state: a bare terminal has nothing assigned, so a pane
/// streaming output still draws blank in the terminals section (#25790).
#[test]
fn bare_terminal_streaming_output_stays_blank() {
    let mut ws = scripted_workspace();
    let beta = ws.pane_for_terminal("term-beta").unwrap();
    ws.pane_mut(beta).new_output = true;
    let terminals = crate::ui::sidebar::terminal_rows(&ws, &Chrome::dark());
    assert_eq!(terminals.len(), 1);
    assert_eq!(terminals[0].state, RowState::Blank);
}

#[test]
fn agent_rows_render_three_lines_with_the_model_slug() {
    let mut ws = Workspace::scripted();
    ws.daemon_mut().set_sidebar_rows(SidebarRows {
        projects: vec![ProjectRow {
            id: "proj-alpha".to_string(),
            name: "alpha".to_string(),
            display_name: "alpha".to_string(),
            ..ProjectRow::default()
        }],
        sessions: [(
            "proj-alpha".to_string(),
            vec![
                SessionRow {
                    id: "sess-effort".to_string(),
                    reference: Some("#77".to_string()),
                    source: Some("codex".to_string()),
                    model: Some("gpt-5".to_string()),
                    reasoning_effort: Some("high".to_string()),
                    ..SessionRow::default()
                },
                SessionRow {
                    id: "sess-bare".to_string(),
                    reference: Some("#78".to_string()),
                    ..SessionRow::default()
                },
            ],
        )]
        .into_iter()
        .collect(),
        ..SidebarRows::default()
    });
    ws.daemon_mut().set_roster(json!({
        "epoch": "e1",
        "seq": 1,
        "entries": [
            {
                "entry_id": "session:sess-effort",
                "session_id": "sess-effort",
                "provider": "codex",
                "model": "gpt-5",
                "terminal": {"terminal_id": "term-effort", "backend": "native"}
            },
            {
                "entry_id": "session:sess-bare",
                "session_id": "sess-bare",
                "provider": "codex",
                "model": "gpt-5",
                "terminal": {"terminal_id": "term-bare", "backend": "native"}
            }
        ]
    }));
    ws.select_project("proj-alpha");
    ws.reconcile_subscribe_first().unwrap();
    for terminal in ["term-effort", "term-bare"] {
        let pane = ws.open_terminal(terminal, "native", "epoch").unwrap();
        ws.pane_mut(pane).label = None;
    }

    let mut chrome = Chrome::dark();
    chrome.sidebar.all_sessions = false;
    chrome.sidebar.all_projects = false;
    let rows = agent_rows(&ws, &chrome);

    assert_eq!(rows[0].height(), 3);
    assert_eq!(rows[0].definition, "default");
    assert_eq!(rows[0].reference, "#77");
    assert_eq!(rows[0].model_slug, "codex/gpt-5-high");
    // The model sits under the title, the task status below it (#24895).
    let model_line = row_second_line(&rows[0], 34, &Chrome::dark());
    assert_eq!(line_text(&model_line), "   codex/gpt-5-high");
    assert!(model_line
        .spans
        .iter()
        .all(|span| !span.style.add_modifier.contains(Modifier::DIM)));
    assert_eq!(
        line_text(&row_third_line(&rows[0], 34, &Chrome::dark())),
        "   "
    );
    // The model takes the theme's model colour in every palette, grays
    // included, and never a state hue (#23416's model-line board).
    let mut mono = Chrome::dark();
    mono.prefs.monochrome = true;
    mono.set_theme(ThemeKind::Dark);
    let mut light = Chrome::dark();
    light.set_theme(ThemeKind::Light);
    for chrome in [Chrome::dark(), light, mono] {
        let p = &chrome.palette;
        let model = row_second_line(&rows[0], 34, &chrome).spans[1].style.fg;
        assert_eq!(model, Some(p.model));
        assert!(model != Some(p.text) && model != Some(p.overlay1));
    }
    assert_eq!(rows[1].model_slug, "codex/gpt-5");
    let fable = SidebarRow {
        model_slug: "claude-fable-5.1-xhigh".into(),
        kind: RowKind::Agent,
        ..SidebarRow::default()
    };
    assert_eq!(
        line_text(&row_second_line(&fable, 34, &Chrome::dark())),
        "   claude-fable-5.1-xhigh",
        "the whole model shows while the width holds it"
    );

    let long = SidebarRow {
        definition: "An extraordinarily long agent name".into(),
        reference: "#77".into(),
        kind: RowKind::Agent,
        ..SidebarRow::default()
    };
    // With title scrolling off a long name truncates; scrolling is covered by
    // an_agent_name_too_long_for_its_row_scrolls_on_the_shared_clock.
    let mut still = Chrome::dark();
    still.prefs.title_scrolling = TitleScrolling::Off;
    let line = line_text(&row_line(&long, 34, &still, 0));
    assert!(line.ends_with(" #77: An extraordinarily long a…"), "{line}");

    let mut all = Chrome::dark();
    all.sidebar.all_sessions = true;
    let rows = agent_rows(&ws, &all);
    let effort = rows
        .iter()
        .find(|row| row.id == "session:sess-effort")
        .expect("effort row");
    assert_eq!(effort.reference, "#77");
    all.prefs.agent_sort = crate::ui::settings::AgentSort::Priority;
    let rows = agent_rows(&ws, &all);
    let effort = rows
        .iter()
        .find(|row| row.id == "session:sess-effort")
        .expect("effort row");
    assert_eq!(effort.reference, "alpha#77");
}

#[test]
fn model_slug_reads_provider_model_effort_and_skips_absent_segments() {
    let slug = |model: Option<&str>, display: Option<&str>, effort: Option<&str>| {
        AgentEntry {
            model: model.map(str::to_owned),
            model_display_name: display.map(str::to_owned),
            effort: effort.map(str::to_owned),
            ..AgentEntry::default()
        }
        .model_slug()
    };
    let with_provider =
        |provider: &str, model: &str, display: Option<&str>, effort: Option<&str>| {
            AgentEntry {
                provider: provider.to_owned(),
                model: Some(model.to_owned()),
                model_display_name: display.map(str::to_owned),
                effort: effort.map(str::to_owned),
                ..AgentEntry::default()
            }
            .model_slug()
        };
    assert_eq!(
        with_provider(
            "claude",
            "claude-opus-5-5",
            Some("Opus 5.5"),
            Some("medium")
        ),
        "claude/claude-opus-5.5-medium"
    );
    assert_eq!(
        with_provider(
            "agy",
            "gemini-3.8-flash",
            Some("Gemini 3.8 Flash (High)"),
            None
        ),
        "antigravity/gemini-3.8-flash-high",
        "a parenthesized effort joins the model, and the agy source reads Antigravity"
    );
    assert_eq!(
        slug(Some("gpt-6-sol"), None, Some("xhigh")),
        "gpt-6-sol-xhigh"
    );
    assert_eq!(
        slug(Some("claude-fable-5-1"), Some("Fable 5.1"), Some("high")),
        "claude-fable-5.1-high"
    );
    assert_eq!(slug(Some("gpt-6-sol"), None, None), "gpt-6-sol");
    assert_eq!(
        slug(None, None, Some("xhigh")),
        "xhigh",
        "a run spawned with an effort before its model is known"
    );
    assert_eq!(slug(None, None, None), "");
}

#[test]
fn machine_detail_keeps_its_color_without_dimming_text() {
    let row = SidebarRow {
        kind: RowKind::Machine,
        label: "mbp".into(),
        detail: "local".into(),
        ..SidebarRow::default()
    };
    let line = row_line(&row, 34, &Chrome::dark(), 0);
    assert!(line_text(&line).contains(" · local"));
    for span in line.spans {
        if span.content.trim().is_empty() {
            continue;
        }
        assert!(
            !span.style.add_modifier.contains(Modifier::DIM),
            "visible span {:?} is dimmed",
            span.content
        );
    }
}

#[test]
fn project_lines_carry_the_toggle_branch_and_counts() {
    let chrome = Chrome::dark();
    let row = SidebarRow {
        id: "proj-alpha".into(),
        label: "alpha".into(),
        branch: Some("main".into()),
        ahead: 2,
        behind: 1,
        group: Some(true),
        active: true,
        ..SidebarRow::default()
    };
    assert_eq!(
        line_text(&row_line(&row, 24, &chrome, 0)),
        "   alpha (main ↑2 ↓1)  ▾"
    );
    // The parenthetical goes whole before the name loses a cell.
    assert_eq!(
        line_text(&row_line(&row, 16, &chrome, 0)),
        "   alpha       ▾"
    );
    assert_eq!(line_text(&row_line(&row, 7, &chrome, 0)), "   a… ▾");
    assert_eq!(line_text(&row_second_line(&row, 24, &chrome)), "");
    let worktree = SidebarRow {
        id: "wt-1".into(),
        label: "feature".into(),
        kind: RowKind::Worktree,
        detail: "#123".into(),
        nested: true,
        last_child: true,
        selected: true,
        ..SidebarRow::default()
    };
    assert_eq!(
        line_text(&row_line(&worktree, 30, &chrome, 0)),
        "▸  └─   feature · #123"
    );
    // With no agent bound the worktree has no state: a blank holds the
    // glyph's cell so the branch stays under the card's name.
    let unbound = SidebarRow {
        state: RowState::Blank,
        ..worktree.clone()
    };
    assert_eq!(
        line_text(&row_line(&unbound, 30, &chrome, 0)),
        "▸  └─   feature · #123"
    );
    let group = SidebarRow {
        id: "group:proj-alpha".into(),
        label: "alpha".into(),
        kind: RowKind::Group,
        ..SidebarRow::default()
    };
    assert_eq!(line_text(&row_line(&group, 12, &chrome, 0)), " alpha ─────");
    assert_eq!(group.height(), 1);
}

#[test]
fn project_glyph_draws_its_counts_beside_the_state() {
    let chrome = Chrome::dark();
    let row = SidebarRow {
        id: "proj-alpha".into(),
        label: "alpha".into(),
        kind: RowKind::Project,
        state: RowState::Working,
        no_live: 2,
        branch: Some("main".into()),
        ..SidebarRow::default()
    };
    // One active agent beside two dead ones reads active with two no-live.
    assert_eq!(
        line_text(&row_line(&row, 24, &chrome, 0)),
        " ▶ ✕2 alpha (main)"
    );
    let quiet = SidebarRow {
        no_live: 0,
        ..row.clone()
    };
    assert_eq!(
        line_text(&row_line(&quiet, 24, &chrome, 0)),
        " ▶ alpha (main)"
    );
}

#[test]
fn agent_lines_carry_needs_you_and_nest_under_their_session() {
    let chrome = Chrome::dark();
    let row = SidebarRow {
        id: "run:term-alpha".into(),
        definition: "Backend".into(),
        reference: "#123".into(),
        model_slug: "gpt-5".into(),
        task: Some(("#123".into(), "Review auth".into())),
        kind: RowKind::Agent,
        state: RowState::Attention,
        ..SidebarRow::default()
    };
    let wide = line_text(&row_line(&row, 60, &chrome, 0));
    assert_eq!(wide, " ⍾ #123: Backend");
    assert_eq!(line_text(&row_second_line(&row, 60, &chrome)), "   gpt-5");
    assert_eq!(
        line_text(&row_third_line(&row, 60, &chrome)),
        "   Task 123: Review auth"
    );
    let idle = SidebarRow {
        state: RowState::Blank,
        ..row.clone()
    };
    assert_eq!(
        line_text(&row_line(&idle, 60, &chrome, 0)),
        "   #123: Backend"
    );
    let nested = SidebarRow {
        nested: true,
        ..row.clone()
    };
    assert_eq!(
        line_text(&row_line(&nested, 60, &chrome, 0)),
        " ├─ ⍾ #123: Backend"
    );
    assert_eq!(
        line_text(&row_second_line(&nested, 60, &chrome)),
        " │    gpt-5"
    );
    assert_eq!(
        line_text(&row_third_line(&nested, 60, &chrome)),
        " │    Task 123: Review auth"
    );
    let descendant = SidebarRow {
        ancestor_branches: vec![true],
        last_child: true,
        ..nested.clone()
    };
    assert_eq!(
        line_text(&row_line(&descendant, 60, &chrome, 0)),
        " │  └─ ⍾ #123: Backend"
    );
    assert_eq!(
        line_text(&row_second_line(&descendant, 60, &chrome)),
        " │       gpt-5"
    );
    assert_eq!(
        line_text(&row_third_line(&descendant, 60, &chrome)),
        " │       Task 123: Review auth"
    );
    let last = SidebarRow {
        last_child: true,
        ..nested
    };
    assert_eq!(
        line_text(&row_third_line(&last, 60, &chrome)),
        "      Task 123: Review auth"
    );
    for width in 0..12 {
        for line in [
            row_second_line(&descendant, width, &chrome),
            row_third_line(&descendant, width, &chrome),
        ] {
            assert!(
                line.width() <= usize::from(width),
                "width {width}: {line:?}"
            );
        }
    }
    let bare = SidebarRow { task: None, ..row };
    assert_eq!(line_text(&row_second_line(&bare, 60, &chrome)), "   gpt-5");
    assert_eq!(line_text(&row_third_line(&bare, 60, &chrome)), "   ");
}

#[test]
fn the_task_line_reads_task_number_colon_title_with_no_glyph() {
    let chrome = Chrome::dark();
    let row = SidebarRow {
        id: "session:holder".into(),
        definition: "Architect".into(),
        reference: "#25485".into(),
        task: Some(("#25485".into(), "Remove stored titles".into())),
        kind: RowKind::Agent,
        ..SidebarRow::default()
    };
    assert_eq!(
        line_text(&row_third_line(&row, 60, &chrome)),
        "   Task 25485: Remove stored titles"
    );
}

#[test]
fn parents_connect_to_their_first_child_on_both_continuation_lines() {
    let chrome = Chrome::dark();
    let parent = SidebarRow {
        kind: RowKind::Agent,
        model_slug: "codex".into(),
        has_children: true,
        ..SidebarRow::default()
    };
    let nested_parent = SidebarRow {
        nested: true,
        last_child: true,
        ..parent.clone()
    };
    let branching_parent = SidebarRow {
        ancestor_branches: vec![true],
        ..nested_parent.clone()
    };
    for (row, prefix) in [
        (&parent, " │ "),
        (&nested_parent, "    │ "),
        (&branching_parent, " │     │ "),
    ] {
        assert_eq!(
            line_text(&row_second_line(row, 60, &chrome)),
            format!("{prefix}codex")
        );
        assert_eq!(
            line_text(&row_third_line(row, 60, &chrome)),
            prefix.to_string()
        );
        for width in 0..12 {
            for line in [
                row_second_line(row, width, &chrome),
                row_third_line(row, width, &chrome),
            ] {
                assert!(
                    line.width() <= usize::from(width),
                    "width {width}: {line:?}"
                );
                let visible_prefix: String = prefix.chars().take(usize::from(width)).collect();
                assert!(line_text(&line).starts_with(&visible_prefix));
            }
        }
    }
}

#[test]
fn marquee_shares_one_period_and_rests_shorter_titles_at_the_start() {
    assert_eq!(
        ticker_window("abcdefghij", 12, 500, 0, TitleScrolling::Left),
        "abcdefghij"
    );
    assert_eq!(
        ticker_window("abcdefghij", 3, 500, 0, TitleScrolling::Left),
        "ab…"
    );
    // Alone, a four-cell overrun rests, walks, parks and jumps home.
    let at =
        |step: u64| ticker_window("abcdefghij", 6, step * TICKER_STEP, 0, TitleScrolling::Left);
    assert_eq!(at(0), "abcdef");
    assert_eq!(at(TICKER_PAUSE - 1), "abcdef");
    assert_eq!(at(TICKER_PAUSE + 2), "cdefgh");
    assert_eq!(at(TICKER_PAUSE + 4), "efghij");
    assert_eq!(at(2 * TICKER_PAUSE + 3), "efghij");
    assert_eq!(at(2 * TICKER_PAUSE + 4), "abcdef");
    // Beside a ten-cell overrun it rests back at the start once its own
    // pass ends, and both restart together (D7).
    let beside = |step: u64| {
        ticker_window(
            "abcdefghij",
            6,
            step * TICKER_STEP,
            10,
            TitleScrolling::Left,
        )
    };
    assert_eq!(beside(TICKER_PAUSE + 4), "efghij");
    assert_eq!(beside(2 * TICKER_PAUSE + 3), "efghij");
    assert_eq!(beside(2 * TICKER_PAUSE + 4), "abcdef");
    assert_eq!(beside(2 * TICKER_PAUSE + 10), "abcdef");
    assert_eq!(beside(3 * TICKER_PAUSE + 12), "cdefgh");
}

#[test]
fn every_overflowing_row_uses_the_selected_scroll_direction() {
    let mut chrome = Chrome::dark();
    chrome.ticker = (TICKER_PAUSE + 2) * TICKER_STEP;
    let row = SidebarRow {
        id: "session:one".into(),
        task: Some(("#1".into(), "abcdefghij".into())),
        kind: RowKind::Agent,
        ..SidebarRow::default()
    };
    assert_eq!(row_travel(&row, 17), 4);
    assert_eq!(row_travel(&row, 60), 0);
    // A plain row scrolls like the active one.
    assert_eq!(
        line_text(&row_third_line(&row, 17, &chrome)),
        "   Task 1: cdefgh"
    );
    // Beside a longer title it reads the same clock, then parks at its
    // end while the longer one walks on.
    chrome.view.title_travel = 10;
    assert_eq!(
        line_text(&row_third_line(&row, 17, &chrome)),
        "   Task 1: cdefgh"
    );
    chrome.ticker = (TICKER_PAUSE + 8) * TICKER_STEP;
    assert_eq!(
        line_text(&row_third_line(&row, 17, &chrome)),
        "   Task 1: efghij"
    );
    // Off truncates like any other title.
    chrome.prefs.title_scrolling = TitleScrolling::Off;
    assert_eq!(
        line_text(&row_third_line(&row, 17, &chrome)),
        "   Task 1: abcde…"
    );

    // Right uses the same clock in the opposite direction.
    chrome.prefs.title_scrolling = TitleScrolling::Right;
    chrome.ticker = 0;
    assert_eq!(
        line_text(&row_third_line(&row, 17, &chrome)),
        "   Task 1: efghij"
    );
    chrome.ticker = (TICKER_PAUSE + 2) * TICKER_STEP;
    assert_eq!(
        line_text(&row_third_line(&row, 17, &chrome)),
        "   Task 1: cdefgh"
    );
}

#[test]
fn the_working_task_lead_stays_fixed_while_only_the_title_scrolls() {
    let mut chrome = Chrome::dark();
    let row = SidebarRow {
        id: "session:one".into(),
        definition: "Codex".into(),
        reference: "#77".into(),
        task: Some(("#13936".into(), "修复 workspace chrome".into())),
        kind: RowKind::Agent,
        ..SidebarRow::default()
    };
    let first = line_text(&row_third_line(&row, 33, &chrome));
    chrome.ticker = (TICKER_PAUSE + 2) * TICKER_STEP;
    let later = line_text(&row_third_line(&row, 33, &chrome));
    assert_eq!(first, "   Task 13936: 修复 workspace chr");
    assert_eq!(later, "   Task 13936: 复 workspace chrom");
    assert!(row_travel(&row, 33) > 0);
}

#[test]
fn a_title_that_fits_beside_the_lead_does_not_scroll() {
    let mut chrome = Chrome::dark();
    let row = SidebarRow {
        id: "session:one".into(),
        definition: "Codex".into(),
        reference: "#77".into(),
        task: Some(("#25480".into(), "short".into())),
        kind: RowKind::Agent,
        ..SidebarRow::default()
    };
    let first = line_text(&row_third_line(&row, 40, &chrome));
    chrome.ticker = (TICKER_PAUSE + 2) * TICKER_STEP;
    assert_eq!(first, "   Task 25480: short");
    assert_eq!(line_text(&row_third_line(&row, 40, &chrome)), first);
    assert_eq!(row_travel(&row, 40), 0);
}

#[test]
fn a_lead_wider_than_the_row_truncates_and_drops_the_title() {
    let chrome = Chrome::dark();
    let row = SidebarRow {
        id: "session:one".into(),
        definition: "Codex".into(),
        reference: "#77".into(),
        task: Some(("#25480".into(), "Review auth".into())),
        kind: RowKind::Agent,
        ..SidebarRow::default()
    };
    assert_eq!(
        line_text(&row_third_line(&row, 14, &chrome)),
        "   Task 25480…"
    );
    assert_eq!(row_travel(&row, 14), 0);
}

#[test]
fn a_worktree_name_too_long_for_its_row_scrolls_on_the_shared_clock() {
    let mut chrome = Chrome::dark();
    let worktree = SidebarRow {
        id: "wt-long".into(),
        label: "feature-with-a-long-name".into(),
        kind: RowKind::Worktree,
        detail: "#123".into(),
        nested: true,
        last_child: true,
        ..SidebarRow::default()
    };
    // The marker, indent, `└─ `, glyph and spacer leave the name 12 cells.
    assert_eq!(worktree_name_budget(&worktree, 20), 12);
    assert_eq!(
        row_travel(&worktree, 20),
        display_width(&worktree.label) - 12
    );
    assert_eq!(
        line_text(&row_line(&worktree, 20, &chrome, 0)),
        "   └─   feature-with"
    );
    chrome.ticker = (TICKER_PAUSE + 2) * TICKER_STEP;
    assert_eq!(
        line_text(&row_line(&worktree, 20, &chrome, 0)),
        "   └─   ature-with-a"
    );

    // A name that fits once its task drops stays still.
    let fits = SidebarRow {
        label: "feature-name".into(),
        ..worktree
    };
    assert_eq!(row_travel(&fits, 20), 0);
    assert_eq!(
        line_text(&row_line(&fits, 20, &chrome, 0)),
        "   └─   feature-name"
    );
}

#[test]
fn an_agent_name_too_long_for_its_row_scrolls_on_the_shared_clock() {
    let mut chrome = Chrome::dark();
    let lane = SidebarRow {
        id: "session:lane".into(),
        definition: "Lane 2 architect gClient chrome".into(),
        reference: "#15398".into(),
        kind: RowKind::Agent,
        ..SidebarRow::default()
    };
    // The marker, glyph and spacer leave 21 of 24 cells and the pinned
    // `#15398: ` takes 8, so the 31-cell title scrolls through 13.
    assert_eq!(row_travel(&lane, 24), 31 - 13);
    assert_eq!(
        line_text(&row_line(&lane, 24, &chrome, 0)),
        "   #15398: Lane 2 archit"
    );
    chrome.ticker = (TICKER_PAUSE + 2) * TICKER_STEP;
    assert_eq!(
        line_text(&row_line(&lane, 24, &chrome, 0)),
        "   #15398: ne 2 architec"
    );
    chrome.ticker = (TICKER_PAUSE + 18) * TICKER_STEP;
    let line = row_line(&lane, 24, &chrome, 0);
    assert_eq!(line_text(&line), "   #15398: Client chrome");
    let reference = line
        .spans
        .iter()
        .find(|span| span.content == "#15398")
        .expect("the reference keeps its own span");
    assert_eq!(reference.style.fg, Some(chrome.palette.identifier));

    chrome.prefs.title_scrolling = TitleScrolling::Off;
    assert_eq!(
        line_text(&row_line(&lane, 24, &chrome, 0)),
        "   #15398: Lane 2 archi…"
    );

    // A row too narrow to pin the reference beside a title truncates.
    chrome.prefs.title_scrolling = TitleScrolling::Left;
    assert_eq!(row_travel(&lane, 10), 0);
    assert_eq!(line_text(&row_line(&lane, 10, &chrome, 0)), "   #15398…");

    // A name that fits stays still.
    let fits = SidebarRow {
        definition: "Lane 2".into(),
        ..lane
    };
    chrome.prefs.title_scrolling = TitleScrolling::Left;
    assert_eq!(row_travel(&fits, 24), 0);
    assert_eq!(
        line_text(&row_line(&fits, 24, &chrome, 0)),
        "   #15398: Lane 2"
    );
}

#[test]
fn a_terminal_row_puts_its_address_at_the_right_edge_while_the_name_leaves_room() {
    let chrome = Chrome::dark();
    let row = SidebarRow {
        id: "terminal:t1".into(),
        label: "zsh".into(),
        kind: RowKind::Terminal,
        detail: "~/Projects/gobby".into(),
        address: "0:0:0:2".into(),
        ..SidebarRow::default()
    };
    assert_eq!(
        line_text(&row_line(&row, 20, &chrome, 0)),
        "   zsh       0:0:0:2"
    );
    assert_eq!(
        line_text(&row_second_line(&row, 20, &chrome)),
        "   ~/Projects/gobby"
    );

    // The name outranks the address.
    let long = SidebarRow {
        label: "cargo-nextest-run".into(),
        ..row
    };
    assert_eq!(
        line_text(&row_line(&long, 20, &chrome, 0)),
        "   cargo-nextest-run"
    );
}

#[test]
fn a_seat_line_one_shares_its_pane_title_beside_its_ref() {
    let mut ws = Workspace::scripted();
    let session = |id: &str, reference: &str| SessionRow {
        id: id.to_string(),
        reference: Some(reference.to_string()),
        ..SessionRow::default()
    };
    ws.daemon_mut().set_sidebar_rows(SidebarRows {
        projects: vec![ProjectRow {
            id: "proj-alpha".to_string(),
            name: "alpha".to_string(),
            display_name: "alpha".to_string(),
            ..ProjectRow::default()
        }],
        sessions: [(
            "proj-alpha".to_string(),
            vec![
                session("sess-named", "#77"),
                session("sess-bare-ref", "#78"),
                session("sess-suffix", "#80"),
            ],
        )]
        .into_iter()
        .collect(),
        ..SidebarRows::default()
    });
    let ids = ["sess-named", "sess-bare-ref", "sess-suffix"];
    let seat = |id: &str| {
        let definition = match id {
            "sess-named" => json!("Architect"),
            "sess-suffix" => json!("Release #80"),
            _ => json!(null),
        };
        json!({
            "entry_id": format!("session:{id}"),
            "session_id": id,
            "definition": definition,
            "provider": "codex",
            "terminal": {"terminal_id": format!("term-{id}"), "backend": "native"}
        })
    };
    let mut entries = ids.map(seat).to_vec();
    entries.push(json!({
        "entry_id": "run:pending",
        "project_id": "proj-alpha",
        "provider": "codex",
        "definition": "Pending definition",
        "terminal": {"terminal_id": "term-pending", "backend": "native"}
    }));
    ws.daemon_mut()
        .set_roster(json!({"epoch": "e1", "seq": 1, "entries": entries}));
    ws.select_project("proj-alpha");
    ws.reconcile_subscribe_first().unwrap();
    let [named, ..] = ids.map(|id| {
        let pane = ws
            .open_terminal(&format!("term-{id}"), "native", "epoch")
            .unwrap();
        ws.pane_mut(pane).label = None;
        pane
    });
    let pending = ws.open_terminal("term-pending", "native", "epoch").unwrap();
    ws.pane_mut(pending).label = Some("Pending title".into());

    let mut chrome = Chrome::dark();
    chrome.open_tab(named, "Fixed tab");
    chrome.sidebar.pinned = true;
    chrome.sidebar.width = 34;
    let rows = agent_rows(&ws, &chrome);
    let line_one = |id: &str| {
        let row = rows
            .iter()
            .find(|row| row.id == format!("session:{id}"))
            .expect("agent row");
        line_text(&row_line(row, 34, &chrome, 0))
    };

    assert_eq!(line_one("sess-named"), "   #77: Architect");
    let pending_row = rows.iter().find(|row| row.id == "run:pending").unwrap();
    assert_eq!(
        line_text(&row_line(pending_row, 34, &chrome, 0)),
        "   Pending title"
    );
    assert_eq!(
        crate::ui::pane_chrome::pane_identity(&ws, &chrome, ws.pane(pending)),
        "Pending title"
    );
    assert_eq!(
        line_one("sess-bare-ref"),
        "   #78: default",
        "a seat with no definition reads default"
    );
    assert_eq!(
        line_one("sess-suffix"),
        "   #80: Release #80",
        "a ref inside the definition is part of the name"
    );

    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
    for (manual, title) in [
        (None, "Architect"),
        (Some("Field notes"), "Field notes"),
        (Some("Field\t\u{202e}\u{1b}notes"), "Field notes"),
        (Some("Final notes"), "Final notes"),
        (None, "Architect"),
    ] {
        ws.pane_mut(named).label = manual.map(str::to_owned);
        chrome.compute_view(&ws, ratatui::layout::Rect::new(0, 0, 120, 40));
        terminal
            .draw(|frame| {
                crate::ui::render_workspace(frame, &ws, &chrome);
            })
            .unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        let expected = format!("#77: {title}");
        assert_eq!(
            screen.matches(&expected).count(),
            2,
            "pane and sidebar title: {screen}"
        );
    }
}

/// The style of the one span in `line` whose text is exactly `text`.
fn span_style(line: &Line<'_>, text: &str) -> Style {
    let mut matches = line.spans.iter().filter(|span| span.content == text);
    let span = matches
        .next()
        .unwrap_or_else(|| panic!("no span {text:?} in {:?}", line.spans));
    assert!(
        matches.next().is_none(),
        "two spans {text:?} in {:?}",
        line.spans
    );
    span.style
}

fn assert_role(line: &Line<'_>, text: &str, fg: Color, bold: bool, case: &str) {
    let style = span_style(line, text);
    assert_eq!(style.fg, Some(fg), "{case}: {text:?} colour");
    assert_eq!(
        style.add_modifier.contains(Modifier::BOLD),
        bold,
        "{case}: {text:?} bold"
    );
}

/// Dark, light, and both in monochrome: the board's roles hold in each, with
/// the colours each chrome actually paints.
fn option_b_chromes() -> Vec<(&'static str, Chrome)> {
    let mut chromes = Vec::new();
    for (name, kind) in [("dark", ThemeKind::Dark), ("light", ThemeKind::Light)] {
        let chrome = Chrome::new(Theme::new(kind));
        let mut mono = Chrome::new(Theme::new(kind));
        mono.palette = Palette::monochrome(&mono.theme);
        chromes.push((name, chrome));
        chromes.push((
            if kind == ThemeKind::Dark {
                "dark mono"
            } else {
                "light mono"
            },
            mono,
        ));
    }
    chromes
}

/// #23280 item 4, Josh's approved Option B board: project names are bold
/// accent, refs and branches take the identifier hue, names and the live
/// task are text, the model line takes the theme's model colour (#23416),
/// and everything else secondary is subtext0. No text is drawn in overlay0
/// or overlay1, which fail AA on the sidebar's grounds.
#[test]
fn sidebar_rows_paint_the_option_b_roles() {
    for (case, chrome) in option_b_chromes() {
        let p = chrome.palette;
        let project = SidebarRow {
            id: "proj-gobby".into(),
            label: "gobby".into(),
            branch: Some("0.5.0".into()),
            ahead: 3,
            behind: 1,
            group: Some(true),
            active: true,
            ..SidebarRow::default()
        };
        let line = row_line(&project, 30, &chrome, 0);
        assert_role(&line, "gobby", p.accent, true, case);
        assert_role(&line, " (", p.subtext0, false, case);
        assert_role(&line, "0.5.0", p.identifier, false, case);
        assert_role(&line, " ↑3", p.green, false, case);
        assert_role(&line, " ↓1", p.subtext0, false, case);
        assert_role(&line, ")", p.subtext0, false, case);

        // A selected project name is accent too; the sidebar re-inks it on
        // the selection fill, where accent may fall under AA
        // (`sidebar::tests::agent_quiet_lines_meet_aa_on_every_row_fill`).
        let selected = SidebarRow {
            id: "proj-site".into(),
            label: "gobby-site".into(),
            branch: Some("main".into()),
            selected: true,
            active: false,
            ..project.clone()
        };
        let line = row_line(&selected, 30, &chrome, 0);
        assert_role(&line, "gobby-site", p.accent, true, case);
        assert_role(&line, "main", p.identifier, false, case);

        let worktree = SidebarRow {
            id: "wt-chrome".into(),
            label: "chrome".into(),
            kind: RowKind::Worktree,
            detail: "#23280".into(),
            nested: true,
            ..SidebarRow::default()
        };
        let line = row_line(&worktree, 30, &chrome, 0);
        assert_role(&line, "chrome", p.identifier, false, case);
        assert_role(&line, " · ", p.subtext0, false, case);
        assert_role(&line, "#23280", p.identifier, false, case);

        let agent = SidebarRow {
            id: "session:one".into(),
            kind: RowKind::Agent,
            reference: "#12217".into(),
            definition: "Claude Code".into(),
            task: Some(("#23280".into(), "gclient".into())),
            model_slug: "claude-opus-5.5-high".into(),
            active: true,
            ..SidebarRow::default()
        };
        let line = row_line(&agent, 30, &chrome, 0);
        assert_role(&line, "#12217", p.identifier, false, case);
        assert_role(&line, ": ", p.subtext0, false, case);
        assert_role(&line, "Claude Code", p.text, true, case);
        let second = row_second_line(&agent, 30, &chrome);
        assert_role(&second, "claude-opus-5.5-high", p.model, false, case);
        let third = row_third_line(&agent, 30, &chrome);
        assert_role(&third, "Task 23280: ", p.text, false, case);
        assert_role(&third, "gclient", p.subtext0, false, case);

        let idle = SidebarRow {
            definition: "Codex".into(),
            task: None,
            model_slug: "gpt-5-codex-high".into(),
            active: false,
            ..agent
        };
        assert_role(
            &row_line(&idle, 30, &chrome, 0),
            "Codex",
            p.text,
            false,
            case,
        );
        let second = row_second_line(&idle, 30, &chrome);
        assert_role(&second, "gpt-5-codex-high", p.model, false, case);
        let third = row_third_line(&idle, 30, &chrome);
        assert!(line_text(&third).trim().is_empty(), "{case}");

        let machine = SidebarRow {
            kind: RowKind::Machine,
            label: "mbp".into(),
            detail: "local".into(),
            ..SidebarRow::default()
        };
        let line = row_line(&machine, 30, &chrome, 0);
        assert_role(&line, "mbp", p.text, false, case);
        assert_role(&line, "local", p.subtext0, false, case);

        let terminal = SidebarRow {
            kind: RowKind::Terminal,
            label: "zsh".into(),
            address: "peer %16".into(),
            detail: "~/Projects/gobby".into(),
            ..SidebarRow::default()
        };
        let line = row_line(&terminal, 30, &chrome, 0);
        assert_role(&line, "zsh", p.text, false, case);
        assert_role(&line, "peer %16", p.subtext0, false, case);
        let second = row_second_line(&terminal, 30, &chrome);
        assert_role(&second, "~/Projects/gobby", p.subtext0, false, case);

        let group = SidebarRow {
            id: "group:proj-gobby".into(),
            label: "gobby".into(),
            kind: RowKind::Group,
            ..SidebarRow::default()
        };
        let line = row_line(&group, 12, &chrome, 0);
        assert_role(&line, "gobby", p.accent, true, case);
        assert_eq!(
            line.spans[2].style.fg,
            Some(p.overlay0),
            "{case}: group rule"
        );

        // overlay0 and overlay1 are rules and idle glyphs, never text.
        for line in [
            row_line(&project, 30, &chrome, 0),
            row_line(&worktree, 30, &chrome, 0),
            row_line(&machine, 30, &chrome, 0),
            row_line(&terminal, 30, &chrome, 0),
            row_second_line(&idle, 30, &chrome),
            row_third_line(&idle, 30, &chrome),
        ] {
            for span in &line.spans {
                let text = span.content.trim();
                if text.is_empty() || text.chars().all(|ch| "○├└─▾▸".contains(ch)) {
                    continue;
                }
                assert!(
                    span.style.fg != Some(p.overlay0) && span.style.fg != Some(p.overlay1),
                    "{case}: text {:?} in an overlay",
                    span.content
                );
            }
        }
    }
}

/// The task line keeps its two roles while it scrolls: the cells from
/// `Task N:` stay text and the title's cells stay subtext0.
#[test]
fn a_scrolling_task_line_keeps_text_and_subtext_roles() {
    let mut chrome = Chrome::dark();
    let p = chrome.palette;
    let row = SidebarRow {
        id: "session:one".into(),
        definition: "Codex".into(),
        reference: "#77".into(),
        task: Some(("#13936".into(), "修复 workspace chrome".into())),
        kind: RowKind::Agent,
        ..SidebarRow::default()
    };
    chrome.ticker = (TICKER_PAUSE + 2) * TICKER_STEP;
    let line = row_third_line(&row, 33, &chrome);
    assert_eq!(line_text(&line), "   Task 13936: 复 workspace chrom");
    assert_role(&line, "Task 13936: ", p.text, false, "scrolled");
    assert_role(&line, "复 workspace chrom", p.subtext0, false, "scrolled");
}

/// Agent line two is the model under the title and line three the task
/// status under the model (#24895).
#[test]
fn an_agent_without_a_task_shows_its_status_line_on_line_three() {
    let chrome = Chrome::dark();
    let row = SidebarRow {
        definition: "synthetic".into(),
        reference: "#15976".into(),
        status_line: Some("Reviewing the ticker".into()),
        kind: RowKind::Agent,
        ..SidebarRow::default()
    };
    assert_eq!(
        line_text(&row_third_line(&row, 40, &chrome)),
        "   Reviewing the ticker"
    );
    assert_eq!(row_travel(&row, 40), 0);
}

fn assert_no_control_characters(line: &Line<'_>) {
    for span in &line.spans {
        assert!(
            !span.content.chars().any(char::is_control),
            "a control character reached the draw: {:?}",
            span.content
        );
    }
}

/// A status line that reached the row with control characters draws only its
/// printable text: no escape, bell or C1 control leaves the sidebar (#25728).
#[test]
fn a_status_line_with_control_characters_draws_only_its_printable_text() {
    let chrome = Chrome::dark();
    let row = SidebarRow {
        definition: "synthetic".into(),
        reference: "#15976".into(),
        status_line: Some(
            "\u{1b}[31mReviewing\u{1b}[0m\tthe\u{b}full\u{c}Agents\u{85}\u{7}tick\u{202e}e\u{2066}r\u{200b}"
                .into(),
        ),
        kind: RowKind::Agent,
        ..SidebarRow::default()
    };
    let line = row_third_line(&row, 64, &chrome);
    assert_eq!(
        line_text(&line),
        "   [31mReviewing[0m the full Agents ticker"
    );
    assert_no_control_characters(&line);
}

/// The scrolling path measures and slices the same stripped text, so every
/// tick of a long line with control characters draws without them (#25728).
#[test]
fn a_long_status_line_with_control_characters_scrolls_without_drawing_them() {
    let mut chrome = Chrome::dark();
    let row = SidebarRow {
        definition: "synthetic".into(),
        reference: "#15976".into(),
        status_line: Some("Reviewing\u{1b}[2J the sidebar ticker across the \u{7}whole row".into()),
        kind: RowKind::Agent,
        ..SidebarRow::default()
    };
    let first = line_text(&row_third_line(&row, 24, &chrome));
    for ticker in [0, TICKER_STEP, (TICKER_PAUSE + 2) * TICKER_STEP] {
        chrome.ticker = ticker;
        assert_no_control_characters(&row_third_line(&row, 24, &chrome));
    }
    assert_ne!(line_text(&row_third_line(&row, 24, &chrome)), first);
}

#[test]
fn a_status_line_longer_than_the_row_scrolls_across_line_three() {
    let mut chrome = Chrome::dark();
    let row = SidebarRow {
        definition: "synthetic".into(),
        reference: "#15976".into(),
        status_line: Some("Reviewing the sidebar ticker across the whole row".into()),
        kind: RowKind::Agent,
        ..SidebarRow::default()
    };
    let first = line_text(&row_third_line(&row, 24, &chrome));
    assert_eq!(first, "   Reviewing the sidebar");
    assert_eq!(
        row_travel(&row, 24),
        0,
        "status must not slow the shared title ticker"
    );
    chrome.ticker = (TICKER_PAUSE + 2) * TICKER_STEP;
    let later = line_text(&row_third_line(&row, 24, &chrome));
    assert_ne!(later, first);
    assert!(later.starts_with("   "), "{later}");
}

#[test]
fn an_agent_with_neither_task_nor_status_line_leaves_line_three_blank() {
    let chrome = Chrome::dark();
    let row = SidebarRow {
        definition: "synthetic".into(),
        reference: "#15976".into(),
        kind: RowKind::Agent,
        ..SidebarRow::default()
    };
    assert_eq!(line_text(&row_third_line(&row, 40, &chrome)).trim(), "");
    assert_eq!(row_travel(&row, 40), 0);
}

#[test]
fn a_task_holder_is_four_lines_with_the_status_under_its_task() {
    let chrome = Chrome::dark();
    let row = SidebarRow {
        definition: "synthetic".into(),
        reference: "#15976".into(),
        task: Some(("#24895".into(), "gclient sidebar".into())),
        status_line: Some("Reviewing the ticker".into()),
        kind: RowKind::Agent,
        ..SidebarRow::default()
    };
    assert_eq!(row.height(), 4);
    assert_eq!(
        line_text(&row_third_line(&row, 40, &chrome)),
        "   Task 24895: gclient sidebar"
    );
    assert_eq!(
        line_text(&row_fourth_line(&row, 40, &chrome)),
        "   Reviewing the ticker"
    );
    // A task holder with no status keeps its fourth line, blank.
    let quiet = SidebarRow {
        status_line: None,
        ..row.clone()
    };
    assert_eq!(quiet.height(), 4);
    assert!(line_text(&row_fourth_line(&quiet, 40, &chrome))
        .trim()
        .is_empty());
}

#[test]
fn an_agent_without_a_task_is_three_lines_with_the_status_on_line_three() {
    let chrome = Chrome::dark();
    let row = SidebarRow {
        definition: "synthetic".into(),
        reference: "#15976".into(),
        status_line: Some("Reviewing the ticker".into()),
        kind: RowKind::Agent,
        ..SidebarRow::default()
    };
    assert_eq!(row.height(), 3);
    assert_eq!(
        line_text(&row_third_line(&row, 40, &chrome)),
        "   Reviewing the ticker"
    );
    assert!(line_text(&row_fourth_line(&row, 40, &chrome)).is_empty());
}

#[test]
fn the_status_under_a_task_has_its_own_marquee_period() {
    let mut chrome = Chrome::dark();
    chrome.view.title_travel = 100;
    let row = SidebarRow {
        definition: "synthetic".into(),
        task: Some(("#1".into(), "t".into())),
        status_line: Some("a status line far longer than the row is wide".into()),
        kind: RowKind::Agent,
        ..SidebarRow::default()
    };
    assert_eq!(row_travel(&row, 23), 0);
    let first = line_text(&row_fourth_line(&row, 23, &chrome));
    let travel = row.status_line.as_ref().unwrap().len() as u64 - 20;
    chrome.ticker = (TICKER_PAUSE + travel) * TICKER_STEP;
    assert_ne!(line_text(&row_fourth_line(&row, 23, &chrome)), first);
    chrome.ticker = (2 * TICKER_PAUSE + travel) * TICKER_STEP;
    assert_eq!(line_text(&row_fourth_line(&row, 23, &chrome)), first);
}

#[test]
fn an_agent_puts_the_model_on_line_two_and_the_task_on_line_three() {
    let chrome = Chrome::dark();
    let row = SidebarRow {
        definition: "synthetic".into(),
        reference: "#15976".into(),
        task: Some(("#24895".into(), "gclient sidebar".into())),
        model_slug: "claude-opus-5.5-medium".into(),
        kind: RowKind::Agent,
        ..SidebarRow::default()
    };
    assert_eq!(
        line_text(&row_second_line(&row, 40, &chrome)),
        "   claude-opus-5.5-medium"
    );
    assert_eq!(
        line_text(&row_third_line(&row, 40, &chrome)),
        "   Task 24895: gclient sidebar"
    );
}

/// A sandboxed agent's lock sits directly before the model on line two (#25233).
#[test]
fn a_sandboxed_agent_marks_its_model_line_and_only_its_model_line() {
    let chrome = Chrome::dark();
    let row = SidebarRow {
        definition: "synthetic".into(),
        reference: "#15976".into(),
        model_slug: "claude-opus-5.5-medium".into(),
        kind: RowKind::Agent,
        sandbox_mark: Some("\u{f023}"),
        ..SidebarRow::default()
    };
    let first = line_text(&row_line(&row, 40, &chrome, 0));
    assert!(first.ends_with(" #15976: synthetic"), "{first}");
    assert!(!first.contains('\u{f023}'), "{first}");
    let plain = SidebarRow {
        sandbox_mark: None,
        ..row.clone()
    };
    let plain_first = line_text(&row_line(&plain, 40, &chrome, 0));
    assert!(plain_first.ends_with(" #15976: synthetic"), "{plain_first}");
    let model = line_text(&row_second_line(&row, 40, &chrome));
    assert!(
        model
            .trim_end()
            .ends_with("claude-opus-5.5-medium \u{f023}"),
        "{model}"
    );
    let plain_model = line_text(&row_second_line(&plain, 40, &chrome));
    assert_eq!(model.find("claude-"), plain_model.find("claude-"));
    assert!(!plain_model.contains('\u{f023}'));
    assert!(!line_text(&row_third_line(&row, 40, &chrome)).contains('\u{f023}'));
}

/// Moving the lock to the model line leaves the title's width budget intact.
#[test]
fn the_sandbox_lock_leaves_the_title_window_unchanged() {
    let row = SidebarRow {
        definition: "An extraordinarily long agent name".into(),
        reference: "#77".into(),
        kind: RowKind::Agent,
        ..SidebarRow::default()
    };
    let sandboxed = SidebarRow {
        sandbox_mark: Some("\u{f023}"),
        ..row.clone()
    };
    let plain_travel = row_travel(&row, 24);
    assert!(plain_travel > 0, "the name must overrun for this to bite");
    assert_eq!(row_travel(&sandboxed, 24), plain_travel);
}

#[test]
fn sandbox_text_fallback_follows_the_model_on_line_two() {
    let chrome = Chrome::dark();
    let row = SidebarRow {
        definition: "Architect".into(),
        reference: "#77".into(),
        model_slug: "codex-gpt-6.1-sol-medium".into(),
        kind: RowKind::Agent,
        sandbox_mark: Some("sbx"),
        ..SidebarRow::default()
    };
    assert!(!line_text(&row_line(&row, 50, &chrome, 0)).contains("sbx"));
    let model = line_text(&row_second_line(&row, 50, &chrome));
    assert!(
        model.trim_end().ends_with("codex-gpt-6.1-sol-medium sbx"),
        "{model}"
    );
    assert!(!line_text(&row_third_line(&row, 50, &chrome)).contains("sbx"));
}

#[test]
fn an_unsandboxed_model_has_no_mark_or_extra_leading_gap() {
    let row = SidebarRow {
        kind: RowKind::Agent,
        model_slug: "codex-gpt-6.1-sol-medium".into(),
        sandbox_mark: None,
        ..SidebarRow::default()
    };
    assert_eq!(
        line_text(&row_second_line(&row, 50, &Chrome::dark())),
        "   codex-gpt-6.1-sol-medium"
    );
}
