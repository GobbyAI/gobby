use std::collections::HashMap;
use std::fmt::Write;

use gobby_core::postgres_pool::Transaction;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{FeedbackError, store::Run};

const OUTCOME_KEYS: [&str; 4] = ["filed", "suppressed", "skipped", "failed"];

pub(super) async fn render(
    tx: &Transaction<'_>,
    previous: Vec<Run>,
    current: &Run,
    findings: &Value,
    actions: &Value,
    resolve_tasks: bool,
) -> Result<String, FeedbackError> {
    let mut rows = Map::new();
    let mut clusters = Vec::new();
    let mut outcomes: [Map<String, Value>; 4] = std::array::from_fn(|_| Map::new());
    let mut deduplicated = 0;
    for (observations, findings, actions) in previous
        .iter()
        .map(|run| {
            (
                run.observations.as_slice(),
                run.findings.as_ref(),
                &run.actions,
            )
        })
        .chain(std::iter::once((
            current.observations.as_slice(),
            Some(findings),
            actions,
        )))
    {
        let ids: std::collections::HashSet<_> = observations
            .iter()
            .filter_map(|row| row["id"].as_str())
            .collect();
        clusters.retain_mut(|cluster: &mut Value| {
            if let Some(covered) = cluster["observation_ids"].as_array_mut() {
                covered.retain(|id| id.as_str().is_some_and(|id| !ids.contains(id)));
                !covered.is_empty()
            } else {
                false
            }
        });
        if let Some(findings) = findings {
            clusters.extend(items(&findings["clusters"]).cloned());
        }
        for row in observations {
            if let Some(id) = row["id"].as_str() {
                rows.insert(id.into(), row.clone());
            }
        }
        for (key, entries) in OUTCOME_KEYS.iter().zip(&mut outcomes) {
            for entry in items(&actions[key]) {
                let identity = entry["task_id"]
                    .as_str()
                    .map_or_else(|| entry.to_string(), str::to_owned);
                entries.insert(identity, entry.clone());
            }
        }
        deduplicated += actions["deduplicated"].as_u64().unwrap_or_default();
    }
    let [filed, suppressed, skipped, _failed] = outcomes;
    let mut out = String::from("# Session-feedback review digest\n\n");
    if current.dry_run {
        out.push_str("**Dry run** — no tasks filed, no rows marked reviewed.\n\n");
    }
    let kind_counts = counters(rows.values().filter_map(|row| row["kind"].as_str()));
    let _ = writeln!(
        out,
        "Rows considered: {}\nCounts by kind: {}\n\n## Clusters",
        rows.len(),
        format_counts(&kind_counts)
    );
    for cluster in &clusters {
        let _ = writeln!(
            out,
            "- **{}** [{}, {} obs]",
            text(&cluster["theme"], "(untitled)"),
            text(&cluster["classification"], "?"),
            items(&cluster["observation_ids"]).count()
        );
        let note = text(&cluster["digest_note"], "").trim();
        if !note.is_empty() {
            let _ = writeln!(out, "  {note}");
        }
    }
    out.push_str("\n## Actions\n");
    for action in filed.values() {
        let fallback = format!("#{}", text(&action["task_id"], "?"));
        let _ = writeln!(
            out,
            "- Filed {}: {}",
            text(&action["task_ref"], &fallback),
            text(&action["title"], "")
        );
    }
    for action in suppressed.values() {
        let matched = action["matched_task_ref"]
            .as_str()
            .map_or_else(String::new, |reference| format!(" ({reference})"));
        let _ = writeln!(
            out,
            "- Suppressed {}{matched}: {}",
            text(&action["title"], "(untitled)"),
            text(&action["reason"], "resolved before filing")
        );
    }
    if deduplicated != 0 {
        let _ = writeln!(out, "- Deduplicated against existing tasks: {deduplicated}");
    }
    for action in skipped.values() {
        let _ = writeln!(out, "- Skipped: {}", text(action, ""));
    }
    if filed.is_empty() && suppressed.is_empty() && skipped.is_empty() && deduplicated == 0 {
        out.push_str("- None\n");
    }
    out.push_str("\n## Shirked found work\n");
    let mut deferred = Vec::new();
    for cluster in &clusters {
        if !matches!(
            cluster["classification"].as_str(),
            Some("defect" | "guidance-gap")
        ) {
            continue;
        }
        let observed: Vec<_> = items(&cluster["observation_ids"])
            .filter_map(Value::as_str)
            .filter_map(|id| rows.get(id))
            .collect();
        if let Some(line) = unresolved_cluster(tx, cluster, &observed, resolve_tasks).await? {
            deferred.push(line);
        }
    }
    if deferred.is_empty() {
        out.push_str("- None — every actionable cluster had a fixed disposition or a filed-task whose task was closed, claimed, or labeled needs-decision/needs-planning/clean-window.\n");
    } else {
        out.push_str("Actionable clusters whose observations were deferred into the survey instead of being filed or fixed in-line per the found-work ladder:\n");
        let _ = writeln!(out, "{}", deferred.join("\n"));
    }
    out.push_str("\n## Other-label audit\n");
    let labels = counters(
        rows.values()
            .filter_map(|row| row["kind_other_label"].as_str()),
    );
    if labels.is_empty() {
        out.push_str("- No `other` observations in this batch.");
    } else {
        for (label, count) in labels {
            let suffix = if count >= 2 {
                " — recurring; consider promoting to the kind enum"
            } else {
                ""
            };
            let _ = writeln!(out, "- `{label}`: {count}{suffix}");
        }
    }
    Ok(out.trim().to_owned())
}

async fn unresolved_cluster(
    tx: &Transaction<'_>,
    cluster: &Value,
    rows: &[&Value],
    resolve_tasks: bool,
) -> Result<Option<String>, FeedbackError> {
    if rows.is_empty() || rows.iter().any(|row| row["disposition"] == "fixed") {
        return Ok(None);
    }
    let mut unclaimed = Vec::new();
    for row in rows.iter().filter(|row| row["disposition"] == "filed-task") {
        let evidence = text(&row["evidence"], "");
        if let Some(reference) = first_task_ref(evidence) {
            if resolve_tasks && task_has_resolution(tx, row, reference).await? {
                return Ok(None);
            }
            if !unclaimed.contains(&reference) {
                unclaimed.push(reference);
            }
        }
    }
    let dispositions = counters(rows.iter().map(|row| text(&row["disposition"], "none")));
    let extra = if unclaimed.is_empty() {
        String::new()
    } else {
        format!("; {} filed unclaimed", unclaimed.join(", "))
    };
    Ok(Some(format!(
        "- **{}** ({} obs; dispositions: {}{extra})",
        text(&cluster["theme"], "(untitled)"),
        rows.len(),
        format_counts(&dispositions)
    )))
}

fn first_task_ref(evidence: &str) -> Option<&str> {
    evidence.match_indices('#').find_map(|(index, _)| {
        let digits = evidence[index + 1..]
            .bytes()
            .take_while(u8::is_ascii_digit)
            .count();
        (digits > 0).then(|| &evidence[index..index + 1 + digits])
    })
}

async fn task_has_resolution(
    tx: &Transaction<'_>,
    row: &Value,
    reference: &str,
) -> Result<bool, FeedbackError> {
    let (Some(session), Ok(number)) = (row["session_id"].as_str(), reference[1..].parse::<i64>())
    else {
        return Ok(false);
    };
    let session = Uuid::parse_str(session)?;
    let row = tx.query_opt(
        "SELECT t.closed_at IS NOT NULL OR t.claimed_by_session_id IS NOT NULL
                OR COALESCE(t.labels ?| ARRAY['needs-decision', 'needs-planning', 'clean-window'], false)
           FROM tasks t JOIN sessions s ON t.project_id = s.project_id
          WHERE s.id = $1 AND t.seq_num = $2::bigint",
        &[&session, &number],
    ).await?;
    Ok(row.is_some_and(|row| row.get(0)))
}

fn counters<'a>(names: impl IntoIterator<Item = &'a str>) -> Vec<(&'a str, usize)> {
    let mut order = Vec::new();
    let mut counts = HashMap::new();
    for name in names {
        let count = counts.entry(name).or_insert_with(|| {
            order.push(name);
            0
        });
        *count += 1;
    }
    let mut ranked: Vec<_> = order.into_iter().map(|name| (name, counts[name])).collect();
    ranked.sort_by_key(|&(_, count)| std::cmp::Reverse(count));
    ranked
}

fn format_counts(counts: &[(&str, usize)]) -> String {
    counts
        .iter()
        .map(|(name, count)| format!("{name} {count}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn text<'a>(value: &'a Value, fallback: &'a str) -> &'a str {
    value.as_str().unwrap_or(fallback)
}

fn items(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}
