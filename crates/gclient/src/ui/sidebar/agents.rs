// upstream: herdr v0.8.0 src/client/shell/agent_sidebar.rs
//! The agents section: one three-line row per roster entry the machine
//! filter and the scope admit — interactive sessions with the agent runs
//! they spawned nested under them, parentless runs at the top level, in tab
//! order or by the selected Agents heading sort (`agent_sort`).
//!
//! The section has two axes: the scope (the focused
//! project's rows, or every project's rows under a dim heading per project)
//! and the machine filter chosen in the machines section (the local
//! machine, one remote machine, or `ALL_MACHINES`).

use std::cmp::Reverse;
use std::collections::{hash_map::Entry, HashMap};

use super::{render_band, render_section_rows, SidebarHits};
use crate::app::project_tabs::TabSet;
use crate::app::sidebar_model::{urgency, AgentEntry, SidebarModel};
use crate::ui::chrome::{Chrome, RowState, WorkspaceView};
use crate::ui::hit::SidebarSection;
use crate::ui::pane_chrome::sandbox_mark;
use crate::ui::settings::AgentSort;
use crate::ui::sidebar_rows::{displayed_project_ids, project_label, RowKind, SidebarRow};
use crate::ui::text::display_width_u16;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::widgets::Paragraph;
use ratatui::Frame;

/// `SidebarState::machine_filter` value that admits every machine.
pub const ALL_MACHINES: &str = "all";
/// Row id prefix of a bare terminal: `terminal:<terminal_id>`.
pub const TERMINAL_ROW: &str = "terminal:";
/// Row id prefix of a project heading of the all-projects list.
const GROUP_ROW: &str = "group:";

/// What the chrome calls the entry, with a session reference when available.
pub fn agent_label(agent: &AgentEntry) -> String {
    agent_name_parts(
        agent.session_ref.as_deref().unwrap_or_default(),
        &agent.name,
    )
    .concat()
}

/// The three styled segments of a title shared by the pane and sidebar.
pub(crate) fn agent_name_parts<'a>(reference: &'a str, title: &'a str) -> [&'a str; 3] {
    let separator = if reference.is_empty() { "" } else { ": " };
    [reference, separator, title]
}

fn short_session_ref(reference: &str) -> &str {
    reference
        .rfind('#')
        .map_or(reference, |at| &reference[at..])
}

/// The filter after `current`: local, then every machine, then each remote
/// machine the model knows, then local again.
pub fn next_machine_filter(model: &SidebarModel, current: Option<&str>) -> Option<String> {
    let remote: Vec<&String> = model
        .machines
        .iter()
        .filter(|machine| **machine != model.local_machine)
        .collect();
    match current {
        None => Some(ALL_MACHINES.to_string()),
        Some(ALL_MACHINES) => remote.first().map(|machine| machine.to_string()),
        Some(machine) => remote
            .iter()
            .position(|candidate| *candidate == machine)
            .and_then(|index| remote.get(index + 1))
            .map(|machine| machine.to_string()),
    }
}

/// Whether the entry is waiting on an attention prompt; an entry the model
/// no longer lists counts as blocked, so a stale row still opens respond.
/// A bare terminal has no prompt to answer.
pub fn agent_blocked<W: WorkspaceView>(ws: &W, entry_id: &str) -> bool {
    if entry_id.starts_with(TERMINAL_ROW) {
        return false;
    }
    ws.sidebar()
        .agents
        .iter()
        .find(|agent| agent.entry_id == entry_id)
        .is_none_or(|agent| agent.state == RowState::Attention)
}

/// Whether the machine filter admits an entry on `machine_id`: the local
/// machine by default, every machine under `ALL_MACHINES`, else the one
/// machine chosen.
pub fn machine_admits<W: WorkspaceView>(ws: &W, chrome: &Chrome, machine_id: &str) -> bool {
    match chrome.sidebar.machine_filter.as_deref() {
        Some(ALL_MACHINES) => true,
        Some(machine) => machine_id == machine,
        None => ws.sidebar().local_machine.is_empty() || machine_id == ws.sidebar().local_machine,
    }
}

/// Whether the scope and the machine filter admit `agent`.
fn admits<W: WorkspaceView>(ws: &W, chrome: &Chrome, agent: &AgentEntry) -> bool {
    let in_scope = chrome.sidebar.all_projects
        || ws
            .focused_project()
            .is_some_and(|focused| agent.project_id == focused);
    in_scope && machine_admits(ws, chrome, &agent.machine_id)
}

/// The tab set the agent's project shows: the active set for the focused
/// project, the stored one for any other.
fn tab_set<'a>(chrome: &'a Chrome, project: &str) -> Option<&'a TabSet> {
    match chrome.project_tabs.focused.as_deref() {
        Some(focused) if focused != project => chrome.project_tabs.sets.get(project),
        _ => Some(chrome.tabs()),
    }
}

/// The tab that shows the agent's pane in its project's set, and its title
/// when the set has more than one tab (the row's tab token).
fn tab_of<W: WorkspaceView>(ws: &W, chrome: &Chrome, agent: &AgentEntry) -> Option<usize> {
    let pane = ws.pane_for_terminal(&agent.terminal_id)?;
    let set = tab_set(chrome, &agent.project_id)?;
    set.tabs.iter().position(|tab| tab.slot_for(pane).is_some())
}

/// An admitted entry with its live state and tab.
struct Visible<'a> {
    agent: &'a AgentEntry,
    state: RowState,
    tab_index: Option<usize>,
}

/// The entries the scope and filter admit, with their live state and tab
/// token, in the `agent_sort` order: by tab (entries without one last) or
/// by urgency then last activity.
fn visible_agents<'a, W: WorkspaceView>(ws: &'a W, chrome: &Chrome) -> Vec<Visible<'a>> {
    let mut agents: Vec<Visible> = ws
        .sidebar()
        .agents
        .iter()
        .filter(|agent| admits(ws, chrome, agent))
        .map(|agent| Visible {
            agent,
            state: agent.state,
            tab_index: tab_of(ws, chrome, agent),
        })
        .collect();
    sort_visible(&mut agents, ws, chrome.prefs.agent_sort);
    agents
}

fn sort_visible<W: WorkspaceView>(agents: &mut [Visible<'_>], ws: &W, sort: AgentSort) {
    let descending = sort != sort.option();
    match sort {
        AgentSort::Grouped => {
            agents.sort_by_key(|visible| visible.tab_index.unwrap_or(usize::MAX));
        }
        AgentSort::Priority => agents.sort_by_key(|visible| {
            (
                Reverse(urgency(visible.state)),
                Reverse(visible.agent.last_activity_at.clone()),
            )
        }),
        AgentSort::SessionAsc | AgentSort::SessionDesc => {
            sort_present(agents, descending, |agent| {
                numeric_ref(agent.session_ref.as_deref())
            });
        }
        AgentSort::NameAsc | AgentSort::NameDesc => {
            sort_present(agents, descending, |agent| {
                let pane = ws
                    .pane_for_terminal(&agent.terminal_id)
                    .map(|id| ws.pane(id));
                let title = agent.pane_title(pane);
                sort_text(&title)
            });
        }
        AgentSort::TaskAsc | AgentSort::TaskDesc => {
            sort_present(agents, descending, |agent| {
                numeric_ref(agent.task_ref.as_deref())
            });
        }
        AgentSort::ModelAsc | AgentSort::ModelDesc => {
            sort_present(agents, descending, |agent| {
                let provider = sort_text(agent.provider_label())?;
                let model = agent
                    .model_display_name
                    .as_deref()
                    .and_then(sort_text)
                    .or_else(|| agent.model.as_deref().and_then(sort_text))?;
                Some((provider, model))
            });
        }
    }
}

fn sort_present<T: Ord>(
    agents: &mut [Visible<'_>],
    descending: bool,
    key: impl Fn(&AgentEntry) -> Option<T>,
) {
    if descending {
        agents.sort_by_cached_key(|visible| {
            let value = key(visible.agent);
            (value.is_none(), Reverse(value))
        });
    } else {
        agents.sort_by_cached_key(|visible| {
            let value = key(visible.agent);
            (value.is_none(), value)
        });
    }
}

fn numeric_ref(value: Option<&str>) -> Option<u64> {
    value?.trim().rsplit('#').next()?.parse().ok()
}

fn sort_text(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_lowercase())
}

/// A row before it is placed: the entry it came from and where it nests.
struct Candidate {
    row: SidebarRow,
    project_id: String,
    session_id: Option<String>,
    parent_session_id: Option<String>,
}

/// The rows: every admitted roster entry as a three-line definition, task
/// and model slug. A run nests under the listed session that spawned it.
/// Priority uses the highest-ranked entry in each subtree. Under the `all` scope
/// the rows sit under a heading per project, in the projects' order,
/// projects with nothing live omitted.
pub fn agent_rows<W: WorkspaceView>(ws: &W, chrome: &Chrome) -> Vec<SidebarRow> {
    let sort = chrome.prefs.agent_sort;
    let sort_within_project = sort.arrow().is_some();
    let project_headings = chrome.sidebar.all_sessions;
    let mut candidates: Vec<Candidate> = visible_agents(ws, chrome)
        .into_iter()
        .map(|visible| agent_candidate(ws, chrome, visible))
        .collect();
    if sort == AgentSort::Priority {
        candidates.sort_by_key(|candidate| Reverse(urgency(candidate.row.state)));
    }
    if !chrome.sidebar.all_projects || (!project_headings && !sort_within_project) {
        return arrange(candidates, sort);
    }
    let mut order = displayed_project_ids(ws, chrome);
    let mut add_project = |id: &str| {
        if !order.iter().any(|project| project == id) {
            order.push(id.to_owned());
        }
    };
    if sort_within_project {
        // An unlisted project's position comes from the roster, even when
        // its agents move within that project.
        for agent in &ws.sidebar().agents {
            add_project(&agent.project_id);
        }
    } else {
        for candidate in &candidates {
            add_project(&candidate.project_id);
        }
    }
    let mut rows = Vec::new();
    for project in order {
        let (own, rest): (Vec<Candidate>, Vec<Candidate>) = candidates
            .into_iter()
            .partition(|candidate| candidate.project_id == project);
        candidates = rest;
        if own.is_empty() {
            continue;
        }
        if project_headings {
            rows.push(SidebarRow {
                id: format!("{GROUP_ROW}{project}"),
                label: project_label(ws, chrome, &project).unwrap_or_else(|| "Project".to_string()),
                kind: RowKind::Group,
                ..SidebarRow::default()
            });
        }
        rows.extend(arrange(own, sort));
    }
    rows
}

/// Keep the selected order among siblings, then emit each subtree together.
fn arrange(mut candidates: Vec<Candidate>, sort: AgentSort) -> Vec<SidebarRow> {
    if sort == AgentSort::Priority {
        rank_priority_subtrees(&mut candidates);
    }
    let sessions: Vec<String> = candidates
        .iter()
        .filter_map(|candidate| candidate.session_id.clone())
        .collect();
    let nests = |candidate: &Candidate| -> bool {
        candidate
            .parent_session_id
            .as_ref()
            .is_some_and(|parent| sessions.contains(parent))
    };
    let (children, parents): (Vec<Candidate>, Vec<Candidate>) =
        candidates.into_iter().partition(nests);
    let mut rows = Vec::new();
    let mut children: Vec<Option<Candidate>> = children.into_iter().map(Some).collect();
    for parent in parents {
        let session = parent.session_id.clone();
        rows.push(parent.row);
        push_children(&session, &mut children, &mut rows, &[]);
    }
    rows
}

fn rank_priority_subtrees(candidates: &mut [Candidate]) {
    let parents: HashMap<_, _> = candidates
        .iter()
        .filter_map(|candidate| {
            Some((
                candidate.session_id.as_deref()?,
                candidate.parent_session_id.as_deref(),
            ))
        })
        .collect();
    let mut best_rank = HashMap::new();
    // The first candidate to reach a session is the most urgent member of
    // its subtree. Stop at an already ranked session, including in a cycle.
    for (rank, candidate) in candidates.iter().enumerate() {
        let mut session = candidate
            .session_id
            .as_deref()
            .or(candidate.parent_session_id.as_deref());
        while let Some(id) = session {
            let Entry::Vacant(slot) = best_rank.entry(id) else {
                break;
            };
            slot.insert(rank);
            session = parents.get(id).copied().flatten();
        }
    }
    let ranks: HashMap<_, _> = candidates
        .iter()
        .enumerate()
        .map(|(rank, candidate)| {
            let rank = candidate
                .session_id
                .as_deref()
                .and_then(|id| best_rank.get(id).copied())
                .unwrap_or(rank);
            (candidate.row.id.clone(), rank)
        })
        .collect();
    candidates.sort_by_key(|candidate| ranks[&candidate.row.id]);
}

/// Move the `children` whose parent is `session` into `rows`, each followed
/// by its own children in turn (a run's run nests too); every candidate
/// is taken once, so a cycle ends.
fn push_children(
    session: &Option<String>,
    children: &mut [Option<Candidate>],
    rows: &mut Vec<SidebarRow>,
    ancestors: &[bool],
) {
    let own: Vec<Candidate> = children
        .iter_mut()
        .filter(|child| {
            child
                .as_ref()
                .is_some_and(|child| child.parent_session_id == *session)
        })
        .filter_map(Option::take)
        .collect();
    let count = own.len();
    if let Some(parent) = rows.last_mut() {
        parent.has_children = count > 0;
    }
    for (index, mut child) in own.into_iter().enumerate() {
        child.row.nested = true;
        child.row.last_child = index + 1 == count;
        child.row.ancestor_branches = ancestors.to_vec();
        let mut descendants = ancestors.to_vec();
        descendants.push(!child.row.last_child);
        let session = child.session_id.clone();
        rows.push(child.row);
        push_children(&session, children, rows, &descendants);
    }
}

/// An agent's session ref as its row and pane corner print it: `#N`, led
/// by the project only where rows from every project mix.
pub(crate) fn agent_reference<W: WorkspaceView>(
    ws: &W,
    chrome: &Chrome,
    agent: &AgentEntry,
) -> String {
    agent
        .session_ref
        .as_deref()
        .map_or_else(String::new, |reference| {
            let project = (chrome.sidebar.all_projects
                && (!chrome.sidebar.all_sessions
                    || chrome.prefs.agent_sort == AgentSort::Priority))
                .then(|| project_label(ws, chrome, &agent.project_id).unwrap_or_default());
            format!(
                "{}{reference}",
                project.as_deref().unwrap_or_default(),
                reference = short_session_ref(reference)
            )
        })
}

fn agent_candidate<W: WorkspaceView>(ws: &W, chrome: &Chrome, visible: Visible<'_>) -> Candidate {
    let Visible { agent, state, .. } = visible;
    let focused = chrome.focused_pane();
    let pane = ws.pane_for_terminal(&agent.terminal_id);
    let title = agent.pane_title(pane.map(|id| ws.pane(id)));
    Candidate {
        row: SidebarRow {
            id: agent.entry_id.clone(),
            definition: title,
            reference: agent_reference(ws, chrome, agent),
            task: agent.task_ref.clone().zip(agent.task_title.clone()),
            status_line: agent.status_line.clone(),
            model_slug: agent.model_slug(),
            label: agent.name.clone(),
            kind: RowKind::Agent,
            state,
            active: focused.is_some() && pane == focused,
            sandbox_mark: sandbox_mark(agent.sandbox, chrome.prefs.nerd_glyphs),
            ..SidebarRow::default()
        },
        project_id: agent.project_id.clone(),
        session_id: agent.session_id.clone(),
        parent_session_id: agent.parent_session_id.clone(),
    }
}

/// Entry ids in attention-walk order: the blocked ones first, then the
/// rest, each in the list's row order.
pub fn attention_order<W: WorkspaceView>(ws: &W, chrome: &Chrome) -> Vec<String> {
    let agents = visible_agents(ws, chrome);
    let blocked = agents
        .iter()
        .filter(|visible| visible.state == RowState::Attention);
    let rest = agents
        .iter()
        .filter(|visible| visible.state != RowState::Attention);
    blocked
        .chain(rest)
        .map(|visible| visible.agent.entry_id.clone())
        .collect()
}

/// Draw the section into `area` (the content rect, without the separator
/// column) and record its hits.
pub(super) fn render_agents(
    frame: &mut Frame,
    area: Rect,
    rows: &[SidebarRow],
    chrome: &Chrome,
    hits: &mut SidebarHits,
) {
    let section = SidebarSection::Agents;
    render_band(frame, area, section.title(), &chrome.palette);
    render_sort_control(frame, area, chrome, hits);
    render_section_rows(frame, area, section, rows, chrome, hits);
}

/// The fixed start of the sort control, after the Agents label and its padding.
pub(crate) const SORT_COLUMN: u16 = 8;

fn render_sort_control(frame: &mut Frame, area: Rect, chrome: &Chrome, hits: &mut SidebarHits) {
    let sort = chrome.prefs.agent_sort;
    let arrow = sort.arrow();
    let available = area.width.saturating_sub(SORT_COLUMN);
    let full = sort.title();
    let decoration = if arrow.is_some() { 4 } else { 2 };
    let title = if display_width_u16(full) + decoration <= available {
        full
    } else {
        match sort.option() {
            AgentSort::Grouped => "Tab",
            AgentSort::Priority => "Prio",
            AgentSort::SessionAsc => "Ref",
            AgentSort::NameAsc => "Pane",
            AgentSort::TaskAsc => "Task",
            _ => "Model",
        }
    };
    let label = arrow.map_or_else(
        || format!("[{title}]"),
        |arrow| format!("[{title} {arrow}]"),
    );
    let width = display_width_u16(&label);
    if area.height == 0 || width > available {
        return;
    }
    let control = Rect::new(area.x + SORT_COLUMN, area.y, width, 1);
    let palette = &chrome.palette;
    let style = Style::new().bg(palette.band).fg(palette.band_ink.text);
    frame.render_widget(Paragraph::new(label).style(style), control);
    hits.agent_sort = Some(control);
    if arrow.is_some() {
        hits.agent_sort_arrow = Some(Rect::new(control.right() - 2, control.y, 1, 1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(id: &str, session: Option<&str>, parent: Option<&str>) -> Candidate {
        Candidate {
            row: SidebarRow {
                id: id.to_string(),
                kind: RowKind::Agent,
                ..SidebarRow::default()
            },
            project_id: String::new(),
            session_id: session.map(str::to_owned),
            parent_session_id: parent.map(str::to_owned),
        }
    }

    #[test]
    fn grouped_rows_nest_a_run_under_a_nested_run() {
        // A session, a run it spawned, a run that run spawned, and a run
        // whose parent is not listed: the chain stays together under the
        // session and the orphan keeps the top level.
        let rows = arrange(
            vec![
                candidate("session:a", Some("a"), None),
                candidate("run:c", Some("c"), Some("b")),
                candidate("run:d", None, Some("zz")),
                candidate("run:b", Some("b"), Some("a")),
            ],
            AgentSort::Grouped,
        );
        let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, ["session:a", "run:b", "run:c", "run:d"]);
        assert!(rows[1].nested && rows[1].last_child);
        assert!(rows[2].nested && rows[2].last_child);
        assert_eq!(rows[1].ancestor_branches, Vec::<bool>::new());
        assert_eq!(rows[2].ancestor_branches, [false]);
        assert!(rows[0].has_children, "parent connects to its only child");
        assert!(rows[1].has_children, "nested parent connects to grandchild");
        assert!(!rows[2].has_children);
        assert!(!rows[3].has_children);
        assert!(!rows[3].nested);
        // Priority keeps the flattened order.
        let rows = arrange(
            vec![
                candidate("run:c", Some("c"), Some("b")),
                candidate("session:a", Some("a"), None),
            ],
            AgentSort::Priority,
        );
        assert_eq!(rows[0].id, "run:c");
        assert!(!rows[0].nested);
        assert!(rows.iter().all(|row| !row.has_children));
    }

    #[test]
    fn grouped_tree_keeps_ancestor_rules_until_the_next_sibling() {
        let rows = arrange(
            vec![
                candidate("session:a", Some("a"), None),
                candidate("session:b", Some("b"), Some("a")),
                candidate("session:c", Some("c"), Some("b")),
                candidate("session:d", Some("d"), Some("a")),
            ],
            AgentSort::Grouped,
        );
        assert!(!rows[1].last_child);
        assert_eq!(rows[2].ancestor_branches, [true]);
        assert!(rows[2].last_child);
        assert!(rows[3].last_child);
        assert!(rows[3].ancestor_branches.is_empty());
    }
}
