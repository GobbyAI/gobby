use super::*;
use crate::app::Workspace;
use crate::theme::ThemeName;
use crate::ui::Action;

fn labels(state: &ContextMenuState) -> Vec<&str> {
    state.items.iter().map(|item| item.label.as_ref()).collect()
}

#[test]
fn new_grid_follows_new_tab_and_arrange_only_changes_existing_panes() {
    let mut ws = Workspace::scripted();
    let pane = ws.open_terminal("term-alpha", "native", "epoch").unwrap();
    let mut chrome = Chrome::dark();
    chrome.open_pane(pane, "alpha");
    let global = build_menu(&ws, &chrome, ContextMenuKind::Global, (0, 0));
    assert_eq!(global.items[0].action, MenuAction::Act(Action::NewTerminal));
    assert_eq!(global.items[1].action, MenuAction::Act(Action::NewTab));
    assert_eq!(global.items[2].action, MenuAction::OpenNewGrid);
    assert_eq!(global.items[2].label, "New grid...");
    let tab = build_menu(&ws, &chrome, ContextMenuKind::Tab(0), (0, 0));
    assert_eq!(tab.items[0].action, MenuAction::Act(Action::NewTab));
    assert_eq!(tab.items[1].action, MenuAction::OpenNewGrid);
    assert_eq!(tab.items[1].label, "New grid...");
    let target = ArrangeTarget {
        tab: chrome.active_tab().unwrap().id.clone(),
        pane: Some(pane),
    };
    let arrange = build_menu(
        &ws,
        &chrome,
        ContextMenuKind::Submenu(Submenu::Arrange(target.clone())),
        (0, 0),
    );
    assert_eq!(arrange.items.len(), 5);
    assert!(arrange.items.iter().all(|item| matches!(&item.action, MenuAction::Arrange { target: actual, .. } if actual == &target)));
}

#[test]
fn view_menu_exposes_sidebar_controls_without_a_section_tree() {
    let ws = Workspace::scripted();
    let mut chrome = Chrome::dark();
    let view = build_menu(
        &ws,
        &chrome,
        ContextMenuKind::MenuBar(MenuBarMenu::View),
        (0, 0),
    );
    assert_eq!(
        &labels(&view)[3..],
        [
            "  Show sidebar",
            "  Pin sidebar",
            "  Show all machines",
            "✓ Show all projects",
            "✓ Group agents by project",
        ]
    );
    assert!(view.items.iter().all(|item| item.enabled));
    chrome.sidebar.all_projects = false;
    let view = build_menu(
        &ws,
        &chrome,
        ContextMenuKind::MenuBar(MenuBarMenu::View),
        (0, 0),
    );
    assert_eq!(view.items[6].label, "  Show all projects");
    assert_eq!(view.items.len(), 7, "project grouping is left out");
}

#[test]
fn selected_theme_and_appearance_choices_remain_enabled() {
    let ws = Workspace::scripted();
    let mut chrome = Chrome::dark();
    for submenu in [Submenu::Theme, Submenu::Appearance] {
        open_menu(&ws, &mut chrome, ContextMenuKind::Submenu(submenu), (0, 0));
        let menu = chrome.menu.as_mut().expect("choice menu is open");
        let selected = menu
            .items
            .iter()
            .position(|item| item.label.starts_with(['✓', '●']))
            .expect("one selected choice");
        menu.selected = selected;
        let selected = &menu.items[selected];
        assert!(selected.enabled);
        assert_eq!(selected.action, MenuAction::Noop);
        assert_eq!(
            activate_menu(&mut chrome).expect("enabled repick").1,
            MenuAction::Noop
        );
        assert!(
            chrome.menu.is_none(),
            "repicking visibly dismisses the menu"
        );
        assert_eq!(chrome.mode, Mode::Terminal);
    }
}

/// Sorting reorders daemon tabs only, so the item waits for two of them;
/// a local draft tab on the bar does not count.
#[test]
fn sort_tabs_needs_two_daemon_tabs_on_the_bar() {
    let mut ws = Workspace::scripted();
    let mut chrome = Chrome::dark();
    for (index, terminal) in ["term-a", "term-b", "term-c"].into_iter().enumerate() {
        let pane = ws.open_terminal(terminal, "native", "epoch").unwrap();
        chrome.open_tab(pane, terminal);
        if index < 2 {
            chrome.tabs_mut().tabs[index].id = format!("daemon-tab-{index}");
        }
    }
    let sort_enabled = |chrome: &Chrome| {
        let menu = build_menu(&ws, chrome, ContextMenuKind::Tab(0), (3, 0));
        let file = build_menu(
            &ws,
            chrome,
            ContextMenuKind::MenuBar(MenuBarMenu::File),
            (0, 0),
        );
        [&menu, &file].map(|menu| menu.items.iter().any(|item| item.label == "Sort tabs A–Z"))
    };
    assert_eq!(sort_enabled(&chrome), [true, true]);

    chrome.tabs_mut().tabs[1].id = "local-draft".to_owned();
    assert_eq!(sort_enabled(&chrome), [false, false]);
}

#[test]
fn a_tab_menu_moves_the_whole_tab_into_another_daemon_tab() {
    let mut ws = Workspace::scripted();
    let mut chrome = Chrome::dark();
    for (index, terminal) in ["term-a", "term-b", "term-c"].into_iter().enumerate() {
        let pane = ws.open_terminal(terminal, "native", "epoch").unwrap();
        chrome.open_tab(pane, terminal);
        chrome.tabs_mut().tabs[index].id = format!("daemon-tab-{index}");
    }
    chrome.tabs_mut().tabs[2].id = "local-draft".to_owned();

    let menu = build_menu(&ws, &chrome, ContextMenuKind::Tab(0), (3, 0));
    let row = menu
        .items
        .iter()
        .find(|item| item.label == "Move to tab ▸")
        .expect("move row");
    assert!(row.enabled);
    let MenuAction::OpenSubmenu(submenu) = row.action.clone() else {
        panic!("the row opens a submenu");
    };
    assert!(apply_local_menu_action(
        &mut ws,
        &mut chrome,
        &MenuAction::OpenSubmenu(submenu)
    ));
    let open = chrome.menu.as_ref().expect("move submenu");
    assert_eq!(
        open.items
            .iter()
            .map(|item| (item.label.as_ref(), item.action.clone()))
            .collect::<Vec<_>>(),
        [(
            "term-b",
            MenuAction::MoveTab {
                from: "daemon-tab-0".to_owned(),
                to: "daemon-tab-1".to_owned(),
            }
        )],
        "only the other daemon tab is a destination"
    );

    let local = build_menu(&ws, &chrome, ContextMenuKind::Tab(2), (3, 0));
    assert!(
        !local.items.iter().any(|item| item.label == "Move to tab ▸"),
        "a local tab has no daemon panes to move"
    );
}

#[test]
fn menus_list_items_per_target_and_state() {
    let mut ws = Workspace::scripted();
    let alpha = ws
        .open_terminal("term-alpha", "native", "epoch")
        .expect("open term-alpha");
    let beta = ws
        .open_terminal("term-beta", "native", "epoch")
        .expect("open term-beta");
    let mut chrome = Chrome::dark();
    chrome.open_pane(alpha, "alpha");
    chrome.open_pane(beta, "beta");
    chrome.compute_view(&ws, Rect::new(0, 0, 100, 30));
    let focused = chrome.focused_pane().expect("focused pane");
    let other = if focused == alpha { beta } else { alpha };

    // A plain, observed, unnamed pane that is not focused, in an
    // unzoomed tab. A scripted terminal is named after its id, so the
    // "unnamed" half has to be said out loud: with a name there, the menu
    // rightly offers to clear it, which the named case below covers.
    ws.pane_mut(other).label = None;
    let menu = build_menu(&ws, &chrome, ContextMenuKind::Pane(other), (10, 5));
    assert_eq!(
        labels(&menu),
        [
            "Rename pane",
            "Swap with focused pane",
            "Split right",
            "Split down",
            "Zoom",
            "Arrange ▸",
            "Copy mode",
            "Send right-clicks to pane",
            "No wakes",
            "Close",
        ],
        "one tab leaves Move to tab ▸ out"
    );
    let tab_id = chrome.tabs().tabs[0].id.clone();
    assert_eq!(menu.items[1].action, MenuAction::SwapWithFocused(other));
    assert_eq!(
        menu.items[5].action,
        MenuAction::OpenSubmenu(Submenu::Arrange(ArrangeTarget {
            tab: tab_id.clone(),
            pane: Some(other),
        })),
        "the pane's Arrange targets its own tab and remembers the pane"
    );
    assert_eq!(menu.items[7].action, MenuAction::TogglePassthrough(other));
    assert_eq!(menu.items[9].action, MenuAction::Act(Action::ClosePane));
    assert_eq!(
        (menu.kind, menu.anchor, menu.selected),
        (ContextMenuKind::Pane(other), (10, 5), 0)
    );

    // The focused pane: named, blocked, zoomed and passing right-clicks
    // through.
    {
        let pane = ws.pane_mut(focused);
        pane.label = Some("build".to_string());
        pane.right_click_passthrough = true;
    }
    let entry_id = format!("run:{}", ws.pane(focused).terminal_id);
    ws.attention.entries.push(crate::daemon::RosterEntry {
        entry_id: entry_id.clone(),
        attention: Some(crate::daemon::Attention {
            kind: Some("actionable".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    });
    chrome.toggle_zoom();
    let menu = build_menu(&ws, &chrome, ContextMenuKind::Pane(focused), (10, 5));
    assert_eq!(
        labels(&menu),
        [
            "Rename pane",
            "Clear pane name",
            "Split right",
            "Split down",
            "Unzoom",
            "Arrange ▸",
            "Respond",
            "Copy mode",
            "Use gclient menu",
            "No wakes",
            "Close",
        ]
    );
    assert_eq!(menu.items[1].action, MenuAction::ClearPaneName(focused));
    assert_eq!(menu.items[6].action, MenuAction::Respond(entry_id));

    let menu = build_menu(&ws, &chrome, ContextMenuKind::Tab(0), (3, 0));
    assert_eq!(
        labels(&menu),
        [
            "New tab",
            "New grid...",
            "Rename tab",
            "Arrange ▸",
            "Close tab"
        ],
        "one tab has nowhere to move and nothing to sort"
    );
    assert_eq!(
        menu.items[3].action,
        MenuAction::OpenSubmenu(Submenu::Arrange(ArrangeTarget {
            tab: tab_id,
            pane: None,
        }))
    );
    assert_eq!(menu.items[4].action, MenuAction::Act(Action::CloseTab));
    let gone = build_menu(&ws, &chrome, ContextMenuKind::Tab(9), (3, 0));
    assert!(
        !labels(&gone).contains(&"Arrange ▸"),
        "a tab index with no tab offers no Arrange"
    );

    let menu = build_menu(&ws, &chrome, ContextMenuKind::Global, (40, 12));
    assert_eq!(
        labels(&menu),
        [
            "New terminal",
            "New tab",
            "New grid...",
            "New project…",
            "Open project…",
            "Settings",
            "Keybinding help",
            "Reload config",
            "Toggle sidebar",
            "Destroy orphaned terminals…",
            "Quit",
        ]
    );
    assert_eq!(menu.items[3].action, MenuAction::Act(Action::NewProject));
    assert_eq!(menu.items[4].action, MenuAction::Act(Action::OpenProject));
    assert_eq!(menu.items[7].action, MenuAction::Act(Action::ReloadConfig));
    assert_eq!(menu.items[10].action, MenuAction::Act(Action::Quit));
    assert!(menu.items.iter().all(|item| item.enabled));

    // Rows sit one cell inside the popup at the anchor: `destroy orphaned
    // terminals…` makes it 31 wide, eleven items make it 13 tall.
    assert_eq!(
        menu_rect(menu.anchor, &menu.items),
        Rect::new(40, 12, 31, 13)
    );
    assert_eq!(menu.item_rects.len(), 11);
    assert_eq!(menu.item_rects[0], Rect::new(41, 13, 29, 1));
    assert_eq!(menu_hit(&menu, 41, 13), Some(0));
    assert_eq!(menu_hit(&menu, 57, 15), Some(2));
    assert_eq!(menu_hit(&menu, 40, 13), None, "the border is not a row");
    assert_eq!(menu_hit(&menu, 45, 23), Some(10), "the last row");
    assert_eq!(
        menu_hit(&menu, 45, 24),
        None,
        "the bottom border is not a row"
    );
    assert_eq!(menu_hit(&menu, 45, 25), None, "below the last row");
    let short = [item("Zoom", MenuAction::Act(Action::Zoom))];
    assert_eq!(
        menu_rect((0, 0), &short).width,
        MENU_MIN_WIDTH,
        "short menus keep the floor width"
    );
}

#[test]
fn global_menu_offers_destroy_orphaned_terminals() {
    let ws = Workspace::scripted();
    let chrome = Chrome::dark();
    let menu = build_menu(&ws, &chrome, ContextMenuKind::Global, (0, 0));
    let item = menu
        .items
        .iter()
        .find(|item| item.action == MenuAction::DestroyOrphans)
        .expect("destroy orphans item");
    assert_eq!(item.label, "Destroy orphaned terminals…");
    assert!(item.enabled, "enabled without knowing the candidates");
}

/// The band menus' items regrouped under the menu bar's titles; Edit acts
/// on the focused pane.
#[test]
fn menu_bar_menus_regroup_items_per_title() {
    let mut ws = Workspace::scripted();
    let alpha = ws
        .open_terminal("term-alpha", "native", "epoch")
        .expect("open term-alpha");
    let mut chrome = Chrome::dark();
    chrome.open_pane(alpha, "alpha");
    chrome.compute_view(&ws, Rect::new(0, 0, 100, 30));
    let focused = chrome.focused_pane().expect("focused pane");
    let menu = |ws: &Workspace, chrome: &Chrome, title| {
        build_menu(ws, chrome, ContextMenuKind::MenuBar(title), (0, 1))
    };
    let actions = |state: &ContextMenuState| -> Vec<MenuAction> {
        state.items.iter().map(|item| item.action.clone()).collect()
    };

    let gobby = menu(&ws, &chrome, MenuBarMenu::Gobby);
    assert_eq!(labels(&gobby), ["Settings", "Reload config", "Quit"]);
    assert_eq!(
        actions(&gobby),
        [
            MenuAction::Act(Action::Settings),
            MenuAction::Act(Action::ReloadConfig),
            MenuAction::Act(Action::Quit),
        ]
    );

    let file = menu(&ws, &chrome, MenuBarMenu::File);
    assert_eq!(
        labels(&file),
        [
            "New terminal",
            "New tab",
            "New grid...",
            "New project…",
            "Open project…",
            "Rename tab",
            "Close tab",
            "Destroy orphaned terminals…",
        ],
        "one tab has nothing to sort"
    );
    assert_eq!(
        actions(&file),
        [
            MenuAction::Act(Action::NewTerminal),
            MenuAction::Act(Action::NewTab),
            MenuAction::OpenNewGrid,
            MenuAction::Act(Action::NewProject),
            MenuAction::Act(Action::OpenProject),
            MenuAction::Act(Action::RenameTab),
            MenuAction::Act(Action::CloseTab),
            MenuAction::DestroyOrphans,
        ]
    );

    // A scripted terminal is named after its id, so its name can be cleared.
    let edit = menu(&ws, &chrome, MenuBarMenu::Edit);
    assert_eq!(
        labels(&edit),
        [
            "Copy mode",
            "Rename pane",
            "Rename tab",
            "Rename terminal",
            "Clear pane name",
            "Send right-clicks to pane",
            "Turn wakes back on for all panes",
        ]
    );
    assert_eq!(edit.items[0].action, MenuAction::Act(Action::CopyMode));
    assert_eq!(
        edit.items[3].action,
        MenuAction::Act(Action::RenameTerminal)
    );
    assert_eq!(edit.items[4].action, MenuAction::ClearPaneName(focused));
    assert_eq!(edit.items[5].action, MenuAction::TogglePassthrough(focused));
    ws.pane_mut(focused).label = None;
    ws.pane_mut(focused).right_click_passthrough = true;
    assert_eq!(
        labels(&menu(&ws, &chrome, MenuBarMenu::Edit)),
        [
            "Copy mode",
            "Rename pane",
            "Rename tab",
            "Rename terminal",
            "Use gclient menu",
            "Turn wakes back on for all panes",
        ]
    );

    // View keeps its sidebar controls against one margin.
    let view = menu(&ws, &chrome, MenuBarMenu::View);
    assert_eq!(
        labels(&view),
        [
            "  Appearance: Dark ▸",
            "  Theme: Restored ▸",
            "  Monochrome",
            "  Show sidebar",
            "  Pin sidebar",
            "  Show all machines",
            "✓ Show all projects",
            "✓ Group agents by project",
        ]
    );
    assert_eq!(
        actions(&view),
        [
            MenuAction::OpenSubmenu(Submenu::Appearance),
            MenuAction::OpenSubmenu(Submenu::Theme),
            MenuAction::ToggleMonochrome,
            MenuAction::Act(Action::ToggleSidebar),
            MenuAction::PinSidebar,
            MenuAction::SetMachineScope(true),
            MenuAction::Act(Action::ToggleProjectsFilter),
            MenuAction::Act(Action::ToggleSessionsScope),
        ]
    );
    assert!(view.items.iter().all(|item| item.enabled));

    let window = menu(&ws, &chrome, MenuBarMenu::Window);
    assert_eq!(
        labels(&window),
        [
            "Split right",
            "Split down",
            "Zoom",
            "Close",
            "Resize mode",
            "Arrange ▸",
        ]
    );
    let active = ArrangeTarget {
        tab: chrome.active_tab().expect("active tab").id.clone(),
        pane: None,
    };
    assert_eq!(
        actions(&window),
        [
            MenuAction::Act(Action::SplitVertical),
            MenuAction::Act(Action::SplitHorizontal),
            MenuAction::Act(Action::Zoom),
            MenuAction::Act(Action::ClosePane),
            MenuAction::Act(Action::ResizeMode),
            MenuAction::OpenSubmenu(Submenu::Arrange(active.clone())),
        ]
    );
    // The submenu holds the existing choices, each fixed to that tab.
    let arrange = build_menu(
        &ws,
        &chrome,
        ContextMenuKind::Submenu(Submenu::Arrange(active.clone())),
        (0, 0),
    );
    assert_eq!(
        labels(&arrange),
        [
            "Even horizontal",
            "Even vertical",
            "Main horizontal",
            "Main vertical",
            "Tiled",
        ]
    );
    let arrange_to = |layout| MenuAction::Arrange {
        layout,
        target: active.clone(),
    };
    assert_eq!(
        actions(&arrange),
        [
            arrange_to(ArrangeLayout::EvenHorizontal),
            arrange_to(ArrangeLayout::EvenVertical),
            arrange_to(ArrangeLayout::MainHorizontal),
            arrange_to(ArrangeLayout::MainVertical),
            arrange_to(ArrangeLayout::Tiled),
        ]
    );
    let bare = menu(&ws, &Chrome::dark(), MenuBarMenu::Window);
    assert!(
        bare.items.is_empty(),
        "with no tab open, Window leaves out every row it cannot act on: {:?}",
        labels(&bare)
    );
    let mut empty = Chrome::dark();
    open_menu(
        &ws,
        &mut empty,
        ContextMenuKind::MenuBar(MenuBarMenu::Window),
        (0, 1),
    );
    assert_eq!(activate_menu(&mut empty), None);
    assert!(
        empty.menu.is_none() && empty.mode == Mode::Terminal,
        "activating an empty menu closes it"
    );

    let help = menu(&ws, &chrome, MenuBarMenu::Help);
    assert_eq!(
        labels(&help),
        ["Keybinds", "Alerts…", "Daemon", "About Gobby"]
    );
    assert_eq!(
        actions(&help),
        [
            MenuAction::Act(Action::Help),
            MenuAction::ShowAlerts,
            MenuAction::ShowDaemon,
            MenuAction::ShowAbout,
        ]
    );

    // The global reset is available even when no pane is focused.
    let edit = menu(&ws, &Chrome::dark(), MenuBarMenu::Edit);
    assert_eq!(labels(&edit), ["Turn wakes back on for all panes"]);
    assert_eq!(actions(&edit), [MenuAction::ResetPaneWakes]);
}

#[test]
fn window_menu_hides_navigation_when_its_only_attention_is_focused() {
    let mut ws = Workspace::scripted();
    let pane = ws
        .open_terminal("term-attention", "native", "epoch")
        .expect("open terminal");
    let mut chrome = Chrome::dark();
    chrome.open_pane(pane, "attention");
    ws.attention.entries.push(crate::daemon::RosterEntry {
        entry_id: format!("run:{}", ws.pane(pane).terminal_id),
        attention: Some(crate::daemon::Attention {
            kind: Some("actionable".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    });

    let menu = build_menu(
        &ws,
        &chrome,
        ContextMenuKind::MenuBar(MenuBarMenu::Window),
        (0, 1),
    );
    let entry_id = format!("run:{}", ws.pane(pane).terminal_id);
    let tail: Vec<_> = menu.items[6..]
        .iter()
        .map(|item| (item.label.as_ref(), item.action.clone()))
        .collect();
    assert_eq!(
        tail,
        [
            ("Respond", MenuAction::Act(Action::Respond)),
            ("Mark seen", MenuAction::MarkSeen(entry_id)),
        ],
        "next and previous would revisit the same pane, so they are left out"
    );
    assert!(menu.items.iter().all(|item| item.enabled));
}

#[test]
fn view_grouping_control_marks_the_value_in_force() {
    let ws = Workspace::scripted();
    let mut chrome = Chrome::dark();
    let items = |chrome: &Chrome| -> Vec<(String, bool)> {
        build_menu(
            &ws,
            chrome,
            ContextMenuKind::MenuBar(MenuBarMenu::View),
            (0, 0),
        )
        .items
        .into_iter()
        .skip(5)
        .map(|item| (item.label.into_owned(), item.enabled))
        .collect()
    };

    assert_eq!(
        items(&chrome),
        [
            ("  Show all machines".to_owned(), true),
            ("✓ Show all projects".to_owned(), true),
            ("✓ Group agents by project".to_owned(), true),
        ]
    );

    chrome.sidebar.all_sessions = false;
    assert_eq!(
        items(&chrome),
        [
            ("  Show all machines".to_owned(), true),
            ("✓ Show all projects".to_owned(), true),
            ("  Group agents by project".to_owned(), true),
        ]
    );

    let menu = build_menu(
        &ws,
        &chrome,
        ContextMenuKind::MenuBar(MenuBarMenu::View),
        (0, 0),
    );
    assert_eq!(
        menu.items[7].action,
        MenuAction::Act(Action::ToggleSessionsScope)
    );
}

#[test]
fn row_menu_labels_orphaned_rows() {
    use serde_json::json;

    let mut ws = Workspace::scripted();
    ws.daemon_mut().set_roster(json!({
        "epoch": "attention-1",
        "seq": 1,
        "entries": [
            {
                "entry_id": "run:term-orphan",
                "terminal": {
                    "terminal_id": "term-orphan",
                    "backend": "native",
                    "state": "orphaned",
                },
            },
            {
                "entry_id": "run:term-live",
                "terminal": {
                    "terminal_id": "term-live",
                    "backend": "native",
                    "state": "live",
                },
            },
        ],
    }));
    ws.reconcile_subscribe_first().expect("scripted roster");
    let chrome = Chrome::dark();

    let menu = build_menu(
        &ws,
        &chrome,
        ContextMenuKind::Agent("run:term-orphan".to_string()),
        (3, 20),
    );
    assert_eq!(
        labels(&menu),
        ["Focus", "Open in new tab", "Destroy orphaned terminal",],
        "nothing unseen leaves Mark seen out"
    );
    assert_eq!(
        menu.items[2].action,
        MenuAction::DestroyTerminal("term-orphan".to_string())
    );

    let menu = build_menu(
        &ws,
        &chrome,
        ContextMenuKind::Agent("run:term-live".to_string()),
        (3, 22),
    );
    assert!(!labels(&menu).contains(&"Close"), "no pane to close");
}

/// 5.3.1: the sidebar rows' menus. A git project with worktree children
/// lists the worktree items and the fold item by its collapsed state, a
/// plain project only rename and close; a worktree row's rename and
/// close act on the tab tagged with it and are disabled until one is; an
/// agent row lists respond while blocked, enables mark seen only while
/// the roster carries an attention id, takes the lease item from its
/// pane's control state, and disables the pane items without a pane.
#[test]
fn row_menus_list_items_per_target_and_state() {
    use crate::daemon::{Checkout, ProjectRow, SidebarRows, SourceStatus, WorktreeRow};
    use serde_json::json;

    let mut ws = Workspace::scripted();
    let blocked = ws
        .open_terminal("term-blocked", "native", "epoch")
        .expect("open term-blocked");
    let held = ws
        .open_terminal("term-held", "native", "epoch")
        .expect("open term-held");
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
        projects: vec![project("proj-git", "git"), project("proj-plain", "plain")],
        statuses: [(
            "proj-git".to_string(),
            SourceStatus {
                current_branch: Some("main".to_string()),
                ..SourceStatus::default()
            },
        )]
        .into_iter()
        .collect(),
        worktrees: vec![WorktreeRow {
            id: "wt-1".to_string(),
            project_id: "proj-git".to_string(),
            branch_name: Some("feature".to_string()),
            worktree_path: "/repos/git/.worktrees/feature".to_string(),
            status: "active".to_string(),
            workspace_role: "client".to_string(),
            ..WorktreeRow::default()
        }],
        ..SidebarRows::default()
    });
    ws.daemon_mut().set_roster(json!({
        "epoch": "attention-1",
        "seq": 1,
        "entries": [
            {
                "entry_id": "run:term-blocked",
                "terminal": {"terminal_id": "term-blocked", "backend": "native"},
                "attention": {"attention_id": "att-1", "kind": "actionable"},
            },
            {
                "entry_id": "run:term-held",
                "terminal": {"terminal_id": "term-held", "backend": "native"},
            },
            {
                "entry_id": "run:term-away",
                "terminal": {"terminal_id": "term-away", "backend": "native"},
            },
        ],
    }));
    ws.select_project("proj-git");
    ws.reconcile_subscribe_first().expect("scripted roster");
    let mut chrome = Chrome::dark();
    chrome.open_pane(blocked, "blocked");
    chrome.open_pane(held, "held");
    let git = || ContextMenuKind::Project("proj-git".to_string());

    // The git project with a child, folded then expanded; the plain one.
    let menu = build_menu(&ws, &chrome, git(), (2, 3));
    assert_eq!(
        labels(&menu),
        [
            "Rename",
            "Close",
            "New worktree",
            "Open worktree…",
            "Expand"
        ]
    );
    assert_eq!(
        menu.items[0].action,
        MenuAction::RenameProject("proj-git".to_string())
    );
    assert_eq!(
        menu.items[1].action,
        MenuAction::CloseProject("proj-git".to_string())
    );
    assert_eq!(
        menu.items[2].action,
        MenuAction::NewWorktree("proj-git".to_string())
    );
    assert_eq!(
        menu.items[3].action,
        MenuAction::OpenWorktree("proj-git".to_string())
    );
    assert_eq!(
        menu.items[4].action,
        MenuAction::ToggleGroup("proj-git".to_string())
    );
    assert!(menu.items.iter().all(|item| item.enabled));
    assert_eq!((menu.kind, menu.anchor), (git(), (2, 3)));
    chrome.sidebar.toggle_group("proj-git");
    let menu = build_menu(&ws, &chrome, git(), (2, 3));
    assert_eq!(labels(&menu)[4], "Collapse");
    let menu = build_menu(
        &ws,
        &chrome,
        ContextMenuKind::Project("proj-plain".to_string()),
        (2, 6),
    );
    assert_eq!(labels(&menu), ["Rename", "Close"]);
    assert_eq!(
        menu.items[1].action,
        MenuAction::CloseProject("proj-plain".to_string())
    );

    // The worktree row: rename and close wait for a tab tagged with it.
    let worktree = || ContextMenuKind::Worktree("wt-1".to_string());
    let menu = build_menu(&ws, &chrome, worktree(), (4, 4));
    assert_eq!(labels(&menu), ["Delete worktree checkout…"]);
    assert_eq!(
        menu.items[0].action,
        MenuAction::RemoveWorktree("wt-1".to_string())
    );
    chrome.active_tab_mut().expect("active tab").worktree_id = Some("wt-1".to_string());
    let menu = build_menu(&ws, &chrome, worktree(), (4, 4));
    assert_eq!(
        labels(&menu),
        ["Rename", "Close", "Delete worktree checkout…"]
    );
    assert_eq!(menu.items[0].action, MenuAction::Act(Action::RenameTab));
    assert_eq!(menu.items[1].action, MenuAction::Act(Action::CloseTab));

    // Agent rows: blocked and observed; plain and held; without a pane.
    let agent = |entry: &str| ContextMenuKind::Agent(entry.to_string());
    let menu = build_menu(&ws, &chrome, agent("run:term-blocked"), (3, 20));
    assert_eq!(
        labels(&menu),
        ["Focus", "Open in new tab", "Respond", "Mark seen", "Close",]
    );
    assert_eq!(
        menu.items[0].action,
        MenuAction::FocusAgent("run:term-blocked".to_string())
    );
    assert_eq!(
        menu.items[1].action,
        MenuAction::OpenAgentInNewTab("run:term-blocked".to_string())
    );
    assert_eq!(
        menu.items[2].action,
        MenuAction::Respond("run:term-blocked".to_string())
    );
    assert_eq!(
        menu.items[3].action,
        MenuAction::MarkSeen("run:term-blocked".to_string())
    );
    assert_ne!(chrome.focused_pane(), Some(blocked));
    assert_eq!(menu.items[4].action, MenuAction::CloseTerminal(blocked));
    assert!(menu.items.iter().all(|item| item.enabled));
    let menu = build_menu(&ws, &chrome, agent("run:term-held"), (3, 22));
    assert_eq!(labels(&menu), ["Focus", "Open in new tab", "Close"]);
    assert_eq!(menu.items[2].action, MenuAction::CloseTerminal(held));
    let menu = build_menu(&ws, &chrome, agent("run:term-away"), (3, 24));
    assert_eq!(labels(&menu), ["Focus", "Open in new tab"]);
}

#[test]
fn agent_row_close_activates_with_the_row_pane_not_the_focused_one() {
    use serde_json::json;

    let mut ws = Workspace::scripted();
    let blocked = ws
        .open_terminal("term-blocked", "native", "epoch")
        .expect("open term-blocked");
    let held = ws
        .open_terminal("term-held", "native", "epoch")
        .expect("open term-held");
    ws.daemon_mut().set_roster(json!({
        "epoch": "attention-1",
        "seq": 1,
        "entries": [{
            "entry_id": "run:term-blocked",
            "terminal": {"terminal_id": "term-blocked", "backend": "native"},
            "attention": {"attention_id": "att-1", "kind": "actionable"},
        }],
    }));
    ws.reconcile_subscribe_first().expect("scripted roster");

    let mut chrome = Chrome::dark();
    chrome.open_pane(blocked, "blocked");
    chrome.open_pane(held, "held");
    assert_eq!(chrome.focused_pane(), Some(held));
    open_menu(
        &ws,
        &mut chrome,
        ContextMenuKind::Agent("run:term-blocked".to_string()),
        (3, 20),
    );
    let menu = chrome.menu.as_mut().expect("agent menu");
    menu.selected = menu
        .items
        .iter()
        .position(|item| item.label == "Close")
        .expect("close terminal item");

    assert_eq!(
        activate_menu(&mut chrome),
        Some((
            ContextMenuKind::Agent("run:term-blocked".to_string()),
            MenuAction::CloseTerminal(blocked),
        ))
    );
    assert_eq!(chrome.focused_pane(), Some(held));
}

/// View › Sidebar › Pin sidebar is a local chrome change both loops apply: it pins
/// the open overlay into a saved column.
#[test]
fn pin_sidebar_pins_the_overlay_into_a_saved_column() {
    let mut ws = Workspace::scripted();
    let home = tempfile::tempdir().expect("temp gobby home");
    ws.set_gobby_home(home.path().to_path_buf());
    let mut chrome = Chrome::dark();
    chrome.sidebar.overlay = true;

    assert!(apply_local_menu_action(
        &mut ws,
        &mut chrome,
        &MenuAction::PinSidebar
    ));
    assert!(chrome.sidebar.pinned && !chrome.sidebar.overlay);
    let saved = crate::prefs::load_prefs(home.path()).expect("load prefs");
    assert!(saved.sidebar_pinned);
}

/// The View menu's theme row opens Dark, Light and System beside it, the
/// first level with the row and the one in force marked; a pick redraws the
/// chrome in it and saves it.
#[test]
fn appearance_row_opens_its_choices_beside_it_and_saves_the_pick() {
    let mut ws = Workspace::scripted();
    let home = tempfile::tempdir().expect("temp gobby home");
    ws.set_gobby_home(home.path().to_path_buf());
    let mut chrome = Chrome::dark();
    // The View title drawn at column 10 opens its menu under it at (10, 1).
    let title = MenuBarMenu::ALL
        .iter()
        .position(|menu| *menu == MenuBarMenu::View)
        .expect("view title");
    chrome.view.menu_title_hit_areas = vec![(title, Rect::new(10, 0, 6, 1))];
    open_menu(
        &ws,
        &mut chrome,
        ContextMenuKind::MenuBar(MenuBarMenu::View),
        (10, 1),
    );
    let view = chrome.menu.as_mut().expect("view menu");
    let appearance_row = view
        .items
        .iter()
        .position(|item| item.action == MenuAction::OpenSubmenu(Submenu::Appearance))
        .expect("appearance row");
    assert_eq!(view.items[appearance_row].label, "  Appearance: Dark ▸");
    view.selected = appearance_row;
    let row = view.item_rects[appearance_row];

    let (kind, action) = activate_menu(&mut chrome).expect("the appearance row is live");
    assert_eq!(kind, ContextMenuKind::MenuBar(MenuBarMenu::View));
    assert_eq!(action, MenuAction::OpenSubmenu(Submenu::Appearance));
    assert!(apply_local_menu_action(&mut ws, &mut chrome, &action));
    assert_eq!(chrome.mode, Mode::ContextMenu);
    let choices = chrome.menu.as_mut().expect("appearance choices");
    assert_eq!(choices.kind, ContextMenuKind::Submenu(Submenu::Appearance));
    assert_eq!(
        choices.item_rects[0].x,
        row.right() + 2,
        "beside the border"
    );
    assert_eq!(choices.item_rects[0].y, row.y, "level with the row");
    assert_eq!(labels(choices), ["● Dark", "  Light", "  System"]);
    let enabled: Vec<bool> = choices.items.iter().map(|item| item.enabled).collect();
    assert_eq!(
        enabled,
        [true, true, true],
        "the one in force stays enabled"
    );

    choices.selected = 1;
    let (kind, action) = activate_menu(&mut chrome).expect("light is a pick");
    assert_eq!(kind, ContextMenuKind::Submenu(Submenu::Appearance));
    assert_eq!(action, MenuAction::SetAppearance("light"));
    assert!(apply_local_menu_action(&mut ws, &mut chrome, &action));
    assert_eq!(chrome.theme.kind, crate::theme::ThemeKind::Light);
    assert_eq!(appearance_row_label(&chrome), "  Appearance: Light ▸");
    let saved = crate::prefs::load_prefs(home.path()).expect("load prefs");
    assert_eq!(saved.theme, "light");
}

#[test]
fn theme_row_lists_the_offered_themes_and_each_pick_draws_and_saves() {
    use crate::theme::ThemeKind;
    let mut ws = Workspace::scripted();
    let home = tempfile::tempdir().expect("temp gobby home");
    ws.set_gobby_home(home.path().to_path_buf());
    let mut chrome = Chrome::dark();
    let theme_menu = |ws: &Workspace, chrome: &Chrome| {
        build_menu(ws, chrome, ContextMenuKind::Submenu(Submenu::Theme), (0, 1))
    };
    let view = build_menu(
        &ws,
        &chrome,
        ContextMenuKind::MenuBar(MenuBarMenu::View),
        (0, 1),
    );
    assert!(view
        .items
        .iter()
        .any(|item| item.action == MenuAction::OpenSubmenu(Submenu::Theme)));

    // System under a dark host, then a light one, lists only the themes it
    // can draw there.
    for (appearance, kind) in [
        ("dark", ThemeKind::Dark),
        ("light", ThemeKind::Light),
        ("system", ThemeKind::Dark),
        ("system", ThemeKind::Light),
    ] {
        let case = format!("{appearance} {kind:?}");
        chrome.prefs.theme = appearance.to_owned();
        chrome.prefs.palette = ThemeName::Restored;
        chrome.set_theme(kind);
        let hosted = appearance == "system";
        let offered: Vec<ThemeName> = ThemeName::ALL
            .into_iter()
            .filter(|name| name.offered(kind, hosted))
            .collect();
        let listed: Vec<MenuAction> = theme_menu(&ws, &chrome)
            .items
            .into_iter()
            .map(|item| item.action)
            .collect();
        let expected: Vec<MenuAction> = offered
            .iter()
            .copied()
            .map(|name| {
                if name == chrome.theme.name {
                    MenuAction::Noop
                } else {
                    MenuAction::SetTheme(name)
                }
            })
            .collect();
        assert_eq!(
            listed, expected,
            "{case}: the offered themes, in catalog order"
        );

        for name in offered {
            let action = MenuAction::SetTheme(name);
            assert!(apply_local_menu_action(&mut ws, &mut chrome, &action));
            assert_eq!(chrome.theme.name, name, "{case}: drawn at once");
            assert_eq!(chrome.theme.kind, kind, "{case}: the appearance holds");
            assert_eq!(chrome.theme.hosted, hosted, "{case}");
            assert_eq!(
                theme_row_label(&chrome),
                format!("  Theme: {} ▸", name.label())
            );
            let choices = theme_menu(&ws, &chrome);
            let marked: Vec<&str> = choices
                .items
                .iter()
                .filter(|item| item.label.starts_with('●'))
                .map(|item| item.label.as_ref())
                .collect();
            assert_eq!(
                marked,
                [format!("● {}", name.label())],
                "{case}: the pick is marked"
            );
            let saved = crate::prefs::load_prefs(home.path()).expect("load prefs");
            assert_eq!(saved.palette, name);
            assert_eq!(saved.theme, appearance);
        }
    }

    // A pick an appearance does not offer stays saved and draws Restored,
    // which the row and the menu then show.
    chrome.prefs.theme = "dark".to_owned();
    chrome.prefs.palette = ThemeName::Ink;
    chrome.set_theme(ThemeKind::Dark);
    assert_eq!(chrome.theme.name, ThemeName::Restored);
    assert_eq!(chrome.prefs.palette, ThemeName::Ink);
    assert_eq!(theme_row_label(&chrome), "  Theme: Restored ▸");
}

/// The flat View machine control sets the filter read by the sidebar rows.
#[test]
fn view_machine_scope_sets_the_filter_the_rows_read() {
    let mut ws = Workspace::scripted();
    let mut chrome = Chrome::dark();
    apply_local_menu_action(&mut ws, &mut chrome, &MenuAction::SetMachineScope(true));
    assert_eq!(
        chrome.sidebar.machine_filter.as_deref(),
        Some(crate::ui::sidebar::ALL_MACHINES)
    );
    apply_local_menu_action(&mut ws, &mut chrome, &MenuAction::SetMachineScope(false));
    assert_eq!(chrome.sidebar.machine_filter, None);
}

/// Window, a tab's menu and a pane's menu each cascade Arrange ▸ from
/// themselves, by keyboard and by mouse, and every choice keeps the tab the
/// opening menu was built for even after another tab becomes active.
#[test]
fn arrange_submenu_cascades_from_window_tab_and_pane_menus() {
    use super::super::modal_input::{route_modal_key, ModalOutcome};
    use crate::app::{route_mouse, MouseOutcome};
    use crate::key_input::KeyInput;
    use crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    let key = |code| KeyInput {
        key: KeyEvent::new(code, KeyModifiers::NONE),
        bytes: Vec::new(),
    };
    let click = |column, row| MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    let mut ws = Workspace::scripted();
    let [alpha, beta, gamma] = ["term-alpha", "term-beta", "term-gamma"].map(|id| {
        ws.open_terminal(id, "native", "epoch")
            .expect("open terminal")
    });
    let mut chrome = Chrome::dark();
    chrome.prefs.mouse_capture = true;
    chrome.open_pane(alpha, "alpha");
    chrome.open_pane(beta, "beta");
    chrome.open_tab(gamma, "gamma");
    assert!(chrome.activate_tab(0));
    let first = chrome.tabs().tabs[0].id.clone();
    let second = chrome.tabs().tabs[1].id.clone();
    let open_on_arrange = |ws: &Workspace, chrome: &mut Chrome, kind: &ContextMenuKind| {
        open_menu(ws, chrome, kind.clone(), (10, 3));
        let menu = chrome.menu.as_mut().expect("open menu");
        menu.selected = menu
            .items
            .iter()
            .position(|item| item.label == "Arrange ▸")
            .expect("arrange row");
        menu.item_rects[menu.selected]
    };

    for (kind, target) in [
        (
            ContextMenuKind::MenuBar(MenuBarMenu::Window),
            ArrangeTarget {
                tab: first.clone(),
                pane: None,
            },
        ),
        (
            ContextMenuKind::Tab(1),
            ArrangeTarget {
                tab: second.clone(),
                pane: None,
            },
        ),
        (
            ContextMenuKind::Pane(beta),
            ArrangeTarget {
                tab: first.clone(),
                pane: Some(beta),
            },
        ),
    ] {
        let submenu = ContextMenuKind::Submenu(Submenu::Arrange(target.clone()));

        // Keyboard: right opens it beside the row, left goes back, right
        // again, then j and Enter pick the second choice.
        let row = open_on_arrange(&ws, &mut chrome, &kind);
        let ModalOutcome::Menu { kind: from, action } =
            route_modal_key(&ws, &mut chrome, &key(KeyCode::Right))
        else {
            panic!("right opens Arrange from {kind:?}");
        };
        assert_eq!(from, kind);
        assert!(apply_local_menu_action(&mut ws, &mut chrome, &action));
        let open = chrome.menu.as_ref().expect("arrange submenu");
        assert_eq!(open.kind, submenu);
        assert_eq!(
            open.parent.as_deref().map(|parent| &parent.kind),
            Some(&kind),
            "it cascades from the menu that offered it"
        );
        assert_eq!(open.item_rects[0].x, row.right() + 2, "beside the border");
        assert_eq!(open.item_rects[0].y, row.y, "level with the row");
        route_modal_key(&ws, &mut chrome, &key(KeyCode::Left));
        assert_eq!(chrome.menu.as_ref().map(|menu| &menu.kind), Some(&kind));
        let ModalOutcome::Menu { action, .. } =
            route_modal_key(&ws, &mut chrome, &key(KeyCode::Char('l')))
        else {
            panic!("l opens Arrange again");
        };
        apply_local_menu_action(&mut ws, &mut chrome, &action);
        // Another tab becoming active does not move the choice.
        chrome.activate_tab(if target.tab == first { 1 } else { 0 });
        route_modal_key(&ws, &mut chrome, &key(KeyCode::Char('j')));
        let ModalOutcome::Menu { kind: from, action } =
            route_modal_key(&ws, &mut chrome, &key(KeyCode::Enter))
        else {
            panic!("enter picks a layout");
        };
        assert_eq!(from, submenu);
        assert_eq!(
            action,
            MenuAction::Arrange {
                layout: ArrangeLayout::EvenVertical,
                target: target.clone(),
            }
        );
        assert!(chrome.menu.is_none(), "a pick closes the cascade");
        chrome.activate_tab(0);

        // Esc dismisses the whole cascade.
        open_on_arrange(&ws, &mut chrome, &kind);
        let ModalOutcome::Menu { action, .. } =
            route_modal_key(&ws, &mut chrome, &key(KeyCode::Right))
        else {
            panic!("right opens Arrange");
        };
        apply_local_menu_action(&mut ws, &mut chrome, &action);
        route_modal_key(&ws, &mut chrome, &key(KeyCode::Esc));
        assert!(chrome.menu.is_none());
        assert_eq!(chrome.mode, Mode::Terminal);

        // Mouse: a click on the row opens it, a click on a choice picks it,
        // and a click outside dismisses it.
        let row = open_on_arrange(&ws, &mut chrome, &kind);
        let MouseOutcome::Menu { action, .. } = route_mouse(&ws, &mut chrome, &click(row.x, row.y))
        else {
            panic!("a click on the row opens Arrange");
        };
        apply_local_menu_action(&mut ws, &mut chrome, &action);
        let tiled = chrome.menu.as_ref().expect("arrange submenu").item_rects[4];
        let MouseOutcome::Menu { action, .. } =
            route_mouse(&ws, &mut chrome, &click(tiled.x, tiled.y))
        else {
            panic!("a click picks a layout");
        };
        assert_eq!(
            action,
            MenuAction::Arrange {
                layout: ArrangeLayout::Tiled,
                target: target.clone(),
            }
        );
        let row = open_on_arrange(&ws, &mut chrome, &kind);
        let MouseOutcome::Menu { action, .. } = route_mouse(&ws, &mut chrome, &click(row.x, row.y))
        else {
            panic!("a click on the row opens Arrange");
        };
        apply_local_menu_action(&mut ws, &mut chrome, &action);
        route_mouse(&ws, &mut chrome, &click(0, 29));
        assert!(chrome.menu.is_none(), "a click outside dismisses it");
    }
}

/// View › Monochrome redraws the chrome in grays at once, keeps the theme,
/// and survives a reload of the prefs.
#[test]
fn monochrome_toggle_grays_the_chrome_and_is_saved() {
    let mut ws = Workspace::scripted();
    let home = tempfile::tempdir().expect("temp gobby home");
    ws.set_gobby_home(home.path().to_path_buf());
    let mut chrome = Chrome::dark();
    let gray = |color| match color {
        ratatui::style::Color::Rgb(r, g, b) => r == g && g == b,
        _ => false,
    };
    assert!(!gray(chrome.palette.accent));
    apply_local_menu_action(&mut ws, &mut chrome, &MenuAction::ToggleMonochrome);
    assert!(chrome.prefs.monochrome);
    assert_eq!(chrome.theme.kind, crate::theme::ThemeKind::Dark);
    for color in [
        chrome.palette.accent,
        chrome.palette.peach,
        chrome.palette.red,
    ] {
        assert!(gray(color), "{color:?}");
    }
    let saved = crate::prefs::load_prefs(home.path()).expect("load prefs");
    assert!(saved.monochrome);
    let mut reloaded = Chrome::dark();
    reloaded.apply_prefs(saved);
    assert_eq!(reloaded.palette.accent, chrome.palette.accent);
    apply_local_menu_action(&mut ws, &mut chrome, &MenuAction::ToggleMonochrome);
    assert!(!gray(chrome.palette.accent));
}
