use std::time::SystemTime;

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use serde_json::Value;

use super::snapshot::{ReportData, Section};

pub(super) fn nominal(data: &ReportData) -> bool {
    [
        Section::Attention,
        Section::Decisions,
        Section::Stalled,
        Section::IdleHolders,
        Section::Escalated,
    ]
    .into_iter()
    .all(|section| data.rows(section).is_empty())
        && data.gaps.is_empty()
        && data.breaching_load().is_none()
}

pub(super) fn markdown(
    data: &ReportData,
    now: SystemTime,
    since: SystemTime,
    zone: Tz,
    baseline: Option<SystemTime>,
) -> String {
    let now = DateTime::<Utc>::from(now);
    let local = now.with_timezone(&zone);
    let mut lines = vec![
        format!(
            "Status, {} {}-{} CT",
            local.format("%Y-%m-%d"),
            DateTime::<Utc>::from(since)
                .with_timezone(&zone)
                .format("%H:%M"),
            local.format("%H:%M")
        ),
        String::new(),
    ];
    if let Some(at) = baseline {
        lines.push(format!(
            "Delta since delivered full report {}",
            DateTime::<Utc>::from(at)
                .with_timezone(&zone)
                .format("%Y-%m-%d %H:%M %Z")
        ));
        lines.push(String::new());
    }
    for (key, title) in [
        (Section::InFlight, "In flight"),
        (Section::Landings, "Landed"),
        (Section::Closed, "Closed"),
        (Section::Escalated, "Escalated"),
        (Section::Decisions, "Decisions needed"),
        (Section::Attention, "Holds, blocked and escalated"),
        (Section::Stalled, "Stalled seats"),
    ] {
        section(
            &mut lines,
            title,
            data.rows(key)
                .iter()
                .map(|row| row_line(key, row, now, zone)),
        );
    }
    if !data.rows(Section::Worktrees).is_empty() {
        section(&mut lines, "Worktrees", [
            "| Branch | Task | Task state | Ahead / behind base | Dirty files | Live seat | Last commit | Owner, next action, blocker | Claim holder / state | Claimed since | Latest attestation | ETA | Landing needs |".to_owned(),
            format!("|{}", "---|".repeat(13)),
        ].into_iter().chain(data.rows(Section::Worktrees).iter().map(|row| worktree_line(row, now, zone))));
    }
    if let Some(load) = data.breaching_load() {
        section(
            &mut lines,
            "Load",
            [format!(
                "- 5-minute load {load:.1} is above {} (one sample)",
                data.threshold
            )],
        );
    }
    section(
        &mut lines,
        "Source gaps",
        data.gaps.iter().map(|gap| format!("- GAP: {gap}")),
    );
    section(
        &mut lines,
        "Removed",
        data.removed.iter().map(|removed| format!("- {removed}")),
    );
    section(
        &mut lines,
        "Idle holders",
        data.rows(Section::IdleHolders).iter().map(|holder| {
            let wait = holder["idle_seconds"].as_f64().map_or_else(
                || "idle time unknown".to_owned(),
                |seconds| format!("idle {}", age(seconds as i64)),
            );
            format!(
                "- #{} {}: {} ({}, {}), {wait}",
                holder["task_seq"],
                text(holder, "task_title", ""),
                text(holder, "agent", "unknown agent"),
                text(holder, "session_id", ""),
                text(holder, "status", "unknown state")
            )
        }),
    );
    if baseline.is_some() && lines.len() == 4 {
        lines.push("No changes since the delivered full report.".into());
    } else if baseline.is_none() && nominal(data) {
        lines.push("Systems nominal".into());
    }
    format!("{}\n", lines.join("\n").trim_end())
}

fn section(lines: &mut Vec<String>, title: &str, rows: impl IntoIterator<Item = String>) {
    let mut rows = rows.into_iter().peekable();
    if rows.peek().is_some() {
        lines.push(format!("## {title}"));
        lines.extend(rows);
        lines.push(String::new());
    }
}

fn row_line(section: Section, row: &Value, now: DateTime<Utc>, zone: Tz) -> String {
    let task = || format!("#{} {}", row["seq"], text(row, "title", ""));
    match section {
        Section::InFlight => {
            let evidence = match (row["stage"].as_str(), row_time(row, "evidence_at")) {
                (Some(stage), Some(time)) => format!(
                    "stage {stage}, evidence {} ago",
                    age((now - time).num_seconds())
                ),
                (Some(stage), None) => format!("stage {stage}, evidence age unknown"),
                _ => "no attestation".into(),
            };
            let claim = row_time(row, "claimed_at").map_or_else(
                || "untimed: no claim interval".into(),
                |time| {
                    format!(
                        "claimed since {} CT",
                        time.with_timezone(&zone).format("%H:%M")
                    )
                },
            );
            format!("- {}: {evidence}; {claim}", task())
        }
        Section::Landings => {
            let sha = text(row, "commit_sha", "");
            let status = match row["verified"].as_bool() {
                Some(true) => "verified on the integration branch",
                Some(false) => "not on the integration branch",
                None => "unverified (integration branch check unavailable)",
            };
            format!("- {}: {} {status}", task(), sha.get(..7).unwrap_or(sha))
        }
        Section::Closed => {
            let elapsed = row["claim_to_close"].as_f64().map_or_else(
                || "untimed (no claim interval)".into(),
                |seconds| age(seconds as i64),
            );
            format!("- {}: claim-to-close {elapsed}", task())
        }
        Section::Escalated => {
            let when = row_time(row, "escalated_at").map_or_else(
                || "time unknown".into(),
                |time| format!("{} CT", time.with_timezone(&zone).format("%H:%M")),
            );
            format!(
                "- {}: escalated {when} ({})",
                task(),
                text(row, "reason", "no reason recorded")
            )
        }
        Section::Decisions => format!("- {}: awaiting an operator decision", task()),
        Section::Attention => format!("- {}: {}", task(), text(row, "state", "")),
        Section::Stalled => {
            let task = row["task_seq"].as_i64().map_or_else(
                || "no task".into(),
                |seq| {
                    format!("#{seq} {}", text(row, "task_title", ""))
                        .trim_end()
                        .to_owned()
                },
            );
            format!("- {}: stalled on {task}", text(row, "session_ref", ""))
        }
        Section::Worktrees | Section::IdleHolders => {
            unreachable!("these sections use specialized renderers")
        }
    }
}

fn worktree_line(row: &Value, now: DateTime<Utc>, zone: Tz) -> String {
    let mut task = row["task_seq"]
        .as_i64()
        .map_or_else(|| "none".into(), |seq| format!("#{seq}"));
    if let Some(title) = row["task_title"].as_str().filter(|title| !title.is_empty()) {
        task.push(' ');
        task.push_str(title);
    }
    let (ahead, dirty) = if row["git_error"].is_null() {
        (
            format!("{} / {}", row["ahead"], row["behind"]),
            row["dirty"].to_string(),
        )
    } else {
        ("git unavailable".into(), "git unavailable".into())
    };
    let last = row_time(row, "last_commit_at").map_or_else(
        || "unknown".into(),
        |time| format!("{} ago", age((now - time).num_seconds())),
    );
    let note = &row["note"];
    let (owner, eta) = if note.is_null() {
        ("UNRECONCILED".into(), "UNRECONCILED")
    } else {
        (
            format!(
                "{} / {} / blocker: {}",
                text(note, "owner", ""),
                text(note, "next_action", ""),
                text(note, "blocker", "none")
            ),
            text(note, "eta", "unknown"),
        )
    };
    let holder = row["holder_session_id"].as_str().map_or_else(
        || "unclaimed".into(),
        |id| {
            format!(
                "{} ({id}) / {}",
                text(row, "holder_agent", "unknown agent"),
                text(row, "holder_status", "unknown state")
            )
        },
    );
    let since = row_time(row, "claimed_at").map_or_else(
        || "none".into(),
        |time| {
            time.with_timezone(&zone)
                .format("%Y-%m-%d %H:%M %Z")
                .to_string()
        },
    );
    let mut needs = format!("target: {}", text(row, "landing_target", "unknown"));
    if let Some(count) = row["open_leaf_count"].as_i64() {
        needs = format!(
            "{count} open leaves; repair: {}; {needs}",
            text(row, "integration_leaf", "unknown")
        );
    }
    let cells = [
        text(row, "branch", ""),
        &task,
        text(row, "task_state", "none"),
        &ahead,
        &dirty,
        if row["live_seat"] == true {
            "yes"
        } else {
            "no"
        },
        &last,
        &owner,
        &holder,
        &since,
        text(row, "stage", "none"),
        eta,
        &needs,
    ];
    format!(
        "| {} |",
        cells.map(|cell| cell.replace('|', "\\|")).join(" | ")
    )
}

fn text<'a>(row: &'a Value, key: &str, default: &'a str) -> &'a str {
    row[key]
        .as_str()
        .filter(|value| !value.is_empty())
        .unwrap_or(default)
}

fn row_time(row: &Value, key: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(row[key].as_str()?)
        .ok()
        .map(|time| time.to_utc())
}

fn age(seconds: i64) -> String {
    let minutes = seconds.max(0) / 60;
    match minutes {
        0..60 => format!("{minutes}m"),
        60..1440 => format!("{}h{:02}m", minutes / 60, minutes % 60),
        _ => format!("{}d{}h", minutes / 1440, (minutes % 1440) / 60),
    }
}
