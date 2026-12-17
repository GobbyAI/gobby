use std::borrow::Cow;
use std::collections::HashMap;

use serde_json::Value;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::{Listing, Terminal};
use crate::command::operator::escape_terminal_text;

struct Row<'a> {
    task: &'a Value,
    prefix: String,
    muted: bool,
    reference: String,
    session: Cow<'a, str>,
}

impl<'a> Row<'a> {
    fn new(task: &'a Value, listing: &'a Listing, prefix: String, ancestor: bool) -> Self {
        let state = &task["state"];
        let owner = state["owner_session_id"].as_str().unwrap_or_default();
        let session = listing.sessions.get(owner).map_or(owner, String::as_str);
        let id = task["id"].as_str().unwrap_or_default();
        let reference = task["seq_num"]
            .as_i64()
            .filter(|&sequence| sequence != 0)
            .map_or_else(
                || {
                    let short_id: String = id.chars().take(8).collect();
                    escape_terminal_text(&short_id).into_owned()
                },
                |sequence| format!("#{sequence}"),
            );
        Self {
            task,
            prefix,
            muted: ancestor || state["is_closed"] == true,
            reference,
            session: escape_terminal_text(session),
        }
    }
}

pub(super) enum Layout {
    Tree,
    Flat,
}

pub(super) fn rows(
    listing: &Listing,
    group_by_project: bool,
    layout: Layout,
    terminal: Terminal,
) -> String {
    let rendered = match layout {
        Layout::Tree => ordered_rows(listing),
        Layout::Flat => listing
            .rows
            .iter()
            .map(|task| Row::new(task, listing, String::new(), false))
            .collect(),
    };
    let id_width = rendered
        .iter()
        .map(|row| visual_width(&row.reference))
        .max()
        .unwrap_or(0)
        .max(6);
    let session_width = rendered
        .iter()
        .map(|row| visual_width(&row.session))
        .max()
        .unwrap_or(0);
    let session_width = if session_width > 0 {
        session_width.max(6)
    } else {
        0
    };
    let separators = 3 + 2 * usize::from(session_width > 0);
    let title_width = terminal
        .width
        .saturating_sub(6 + id_width + session_width + separators + 1)
        .max(1);

    let mut output = String::new();
    let groups = groups(&rendered, listing, group_by_project);
    for (index, (project, group)) in groups.into_iter().enumerate() {
        if group_by_project {
            if index > 0 {
                output.push('\n');
            }
            let header = format!("{} ({})", escape_terminal_text(project), group.len());
            output.push_str(&dim(header, terminal.color));
            output.push('\n');
        }
        for row in group {
            let line = render_row(row, id_width, title_width, session_width, terminal.color);
            output.push_str(&line);
            output.push('\n');
        }
    }
    output
}

fn ordered_rows(listing: &Listing) -> Vec<Row<'_>> {
    let tasks: Vec<_> = listing.rows.iter().chain(&listing.ancestors).collect();
    let index: HashMap<_, _> = tasks
        .iter()
        .enumerate()
        .filter_map(|(index, task)| task["id"].as_str().map(|id| (id, index)))
        .collect();
    let root = tasks.len();
    let mut children = vec![Vec::new(); root + 1];
    for (position, task) in tasks.iter().enumerate() {
        let parent = task["parent_task_id"]
            .as_str()
            .and_then(|id| index.get(id).copied())
            .unwrap_or(root);
        children[parent].push(position);
    }

    let mut ordered = Vec::with_capacity(tasks.len());
    let mut visited = vec![false; tasks.len()];
    // After roots, include any remaining tasks from malformed cyclic hierarchies.
    for start in children[root].iter().copied().chain(0..tasks.len()) {
        if visited[start] {
            continue;
        }
        let mut pending = vec![(start, String::new(), String::new())];
        while let Some((position, prefix, indent)) = pending.pop() {
            if std::mem::replace(&mut visited[position], true) {
                continue;
            }
            ordered.push(Row::new(
                tasks[position],
                listing,
                prefix,
                position >= listing.rows.len(),
            ));
            let siblings = &children[position];
            for (index, child) in siblings.iter().copied().enumerate().rev() {
                let last = index + 1 == siblings.len();
                let branch = if last { "└── " } else { "├── " };
                let continuation = if last { "    " } else { "│   " };
                pending.push((
                    child,
                    format!("{indent}{branch}"),
                    format!("{indent}{continuation}"),
                ));
            }
        }
    }
    ordered
}

fn groups<'a, 'r>(
    rows: &'r [Row<'a>],
    listing: &'a Listing,
    group_by_project: bool,
) -> Vec<(&'a str, Vec<&'r Row<'a>>)> {
    if !group_by_project {
        return vec![("", rows.iter().collect())];
    }
    let mut by_name = HashMap::<_, usize>::new();
    let mut groups: Vec<(&str, Vec<&Row<'_>>)> = Vec::new();
    for row in rows {
        let project = row.task["project_id"].as_str().unwrap_or_default();
        let name = listing
            .projects
            .get(project)
            .map_or("(no project)", String::as_str);
        let position = *by_name.entry(name).or_insert_with(|| {
            groups.push((name, Vec::new()));
            groups.len() - 1
        });
        groups[position].1.push(row);
    }
    groups.sort_by_cached_key(|(_, rows)| {
        std::cmp::Reverse(
            rows.iter()
                .filter_map(|row| row.task["updated_at"].as_str())
                .max(),
        )
    });
    groups
}

fn render_row(
    row: &Row<'_>,
    id_width: usize,
    title_width: usize,
    session_width: usize,
    color: bool,
) -> String {
    let state = &row.task["state"];
    let priority = match row.task["priority"].as_i64() {
        Some(0) => "🟣",
        Some(1) => "🔴",
        Some(2) => "🟡",
        Some(3) => "🔵",
        _ => "⚪",
    };
    let letter = if state["is_closed"] == true {
        'C'
    } else {
        state_letter(&state["name"])
    };
    let mut flags = String::new();
    if state["is_blocked"] == true {
        flags.push('B');
    }
    if state["is_escalated"] == true {
        flags.push('E');
    }
    let title = format!(
        "{}{}",
        row.prefix,
        escape_terminal_text(row.task["title"].as_str().unwrap_or_default())
    );
    let title = truncate(&title, title_width);
    let mut line = String::new();
    push_column(&mut line, priority, 2);
    line.push(letter);
    push_column(&mut line, &flags, 3);
    line.push(' ');
    push_column(&mut line, &row.reference, id_width);
    line.push_str("  ");
    push_column(&mut line, &title, title_width);
    if session_width > 0 {
        line.push_str("  ");
        let mut session = String::new();
        push_column(&mut session, &row.session, session_width);
        line.push_str(&dim(session, color && !row.session.is_empty()));
    }
    dim(line, color && row.muted)
}

fn state_letter(state: &Value) -> char {
    match state.as_str() {
        Some("open") => 'O',
        Some("in_progress") => 'I',
        Some("blocked") => 'B',
        Some("needs_human") => 'H',
        Some("deferred") => 'D',
        Some("escalated") => 'E',
        Some("closed") => 'C',
        _ => '?',
    }
}

fn dim(text: String, enabled: bool) -> String {
    if enabled {
        format!("\x1b[2m{text}\x1b[0m")
    } else {
        text
    }
}

fn visual_width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

fn push_column(output: &mut String, text: &str, width: usize) {
    output.push_str(text);
    output.extend(std::iter::repeat_n(
        ' ',
        width.saturating_sub(visual_width(text)),
    ));
}

fn truncate(text: &str, width: usize) -> std::borrow::Cow<'_, str> {
    if visual_width(text) <= width {
        return text.into();
    }
    let mut available = width.saturating_sub(1);
    let mut result = String::new();
    for character in text.chars() {
        let used = UnicodeWidthChar::width(character).unwrap_or(0);
        if used > available {
            break;
        }
        available -= used;
        result.push(character);
    }
    result.push('…');
    result.into()
}
