use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Output;
use std::time::Duration;

use chrono::DateTime;
use gobby_core::postgres_pool::Pool;
use gobby_tasks::write::create::{NewTask, create_task};
use serde_json::{Value, json};
use tokio::process::Command;
use uuid::Uuid;

use super::{
    FeedbackConfig, FeedbackError,
    findings::{Cluster, Findings, Proposal},
    store,
};

const EPIC_TITLE: &str = "[Gobby Feedback - Reviewed Findings]";
const TASK_VALIDATION: &str = "The recurring feedback theme is resolved or explicitly declined: the referenced observations no longer reproduce, or the decline reason is recorded on this task.";
const EPIC_DESCRIPTION: &str = "Findings filed by the nightly session-feedback review loop. The loop locates this epic by its exact title and recreates it when missing, so keep the title unchanged. A human verifier triages the children.";
const FEEDBACK_LABEL: &str = "feedback-review";
const OBSERVATIONS: &str = "Observations (session_feedback.id):";
const ADDITIONAL: &str = "Additional observations (session_feedback.id):";

pub(super) struct Filing<'a> {
    pub pool: &'a Pool,
    pub config: &'a FeedbackConfig,
    pub run: &'a store::Run,
    pub findings: &'a Value,
    pub actions: &'a mut Value,
}

struct Task {
    id: Uuid,
    seq: i64,
    title: String,
    description: Option<String>,
    task_type: String,
}

impl Task {
    fn from_row(row: &tokio_postgres::Row) -> Result<Self, FeedbackError> {
        Ok(Self {
            id: row.try_get("id")?,
            seq: row.try_get("seq_num")?,
            title: row.try_get("title")?,
            description: row.try_get("description")?,
            task_type: row.try_get("task_type")?,
        })
    }

    fn reference(&self) -> String {
        format!("#{}", self.seq)
    }
}

pub(super) fn initial_outcomes(findings: &Findings) -> Value {
    let retained: Vec<_> = findings
        .clusters
        .iter()
        .filter(|cluster| cluster.actionable().is_none())
        .map(|cluster| {
            json!({
                "observation_ids": cluster.observation_ids,
                "classification": cluster.classification.as_str(),
                "reason": cluster.digest_note,
            })
        })
        .collect();
    json!({
        "filed": [], "deduplicated": 0, "suppressed": [], "skipped": [],
        "deferred": [], "failed": [], "retained": retained,
    })
}

pub(super) async fn apply(
    filing: &mut Filing<'_>,
    findings: &Findings,
) -> Result<(), FeedbackError> {
    let proposals: Vec<_> = findings
        .clusters
        .iter()
        .zip(filing.findings["clusters"].as_array().into_iter().flatten())
        .filter_map(|(cluster, raw)| {
            cluster
                .actionable()
                .map(|proposal| (cluster, proposal, &raw["proposed_task"]))
        })
        .collect();
    if proposals.is_empty() {
        return Ok(());
    }
    if filing.run.dry_run {
        append(filing.actions, "skipped", json!("dry_run: no tasks filed"));
        return Ok(());
    }
    let Some(project) = project(filing.pool).await? else {
        for (cluster, _, proposal) in proposals {
            append(
                filing.actions,
                "failed",
                failure(cluster, proposal, "no project named 'gobby'"),
            );
        }
        return Ok(());
    };
    let mut open = open_tasks(filing.pool, project).await?;
    let epic = match open
        .iter()
        .find(|task| task.task_type == "epic" && task.title == EPIC_TITLE)
    {
        Some(task) => task.id.to_string(),
        None => {
            create_task(
                filing.pool,
                &NewTask {
                    project_id: project.to_string(),
                    title: EPIC_TITLE.into(),
                    description: Some(EPIC_DESCRIPTION.into()),
                    parent_task_id: None,
                    priority: 2,
                    task_type: "epic".into(),
                    labels: Some(vec![FEEDBACK_LABEL.into()]),
                    category: None,
                    validation_criteria: None,
                    implementation_domain: None,
                },
            )
            .await?
        }
    };
    filing.actions["epic_task_id"] = json!(epic);
    let cap = filing.config.max_tasks_per_run;
    for (cluster, proposal, raw_proposal) in proposals.iter().take(cap) {
        if let Err(error) =
            apply_cluster(filing, &project, &epic, &mut open, cluster, proposal).await
        {
            append(
                filing.actions,
                "failed",
                failure(cluster, raw_proposal, &error.to_string()),
            );
        }
        store::checkpoint(filing.pool, filing.run.id, filing.findings, filing.actions).await?;
    }
    let overflow = proposals.len().saturating_sub(cap);
    if overflow > 0 {
        append(
            filing.actions,
            "skipped",
            json!(format!("task cap reached; {overflow} proposal(s) deferred")),
        );
        for (cluster, _, proposal) in proposals.into_iter().skip(cap) {
            append(
                filing.actions,
                "deferred",
                json!({
                    "observation_ids": cluster.observation_ids, "proposal": proposal, "reason": "task cap reached",
                }),
            );
        }
    }
    Ok(())
}

async fn apply_cluster(
    filing: &mut Filing<'_>,
    project: &Uuid,
    epic: &str,
    open: &mut Vec<Task>,
    cluster: &Cluster,
    proposal: &Proposal,
) -> Result<(), FeedbackError> {
    let title = proposal.title.trim();
    if title.is_empty() {
        return Err(FeedbackError::Invalid(
            "actionable proposal has no task title".into(),
        ));
    }
    if let Some(task) = open.iter_mut().find(|task| duplicate(task, cluster, title)) {
        append_observations(filing.pool, task, &cluster.observation_ids).await?;
        filing.actions["deduplicated"] =
            json!(filing.actions["deduplicated"].as_u64().unwrap_or_default() + 1);
        append(
            filing.actions,
            "suppressed",
            json!({
                "title": title, "observation_ids": cluster.observation_ids,
                "matched_task_ref": task.reference(), "reason": "matched open task",
            }),
        );
        return Ok(());
    }
    let verification = verify_paths(&filing.config.project_root, filing.run, cluster).await?;
    let mut labels = vec![
        FEEDBACK_LABEL.into(),
        "llm-reviewed".into(),
        "awaiting-human-review".into(),
    ];
    let mut priority = proposal
        .priority
        .as_ref()
        .and_then(serde_json::Number::as_i64)
        .unwrap_or(2);
    if !verification.missing.is_empty() {
        labels.push("unverified-premise".into());
        priority = 3;
    }
    if verification.touch.is_some() {
        labels.push("possibly-fixed".into());
    }
    let id = create_task(
        filing.pool,
        &NewTask {
            project_id: project.to_string(),
            title: title.into(),
            description: Some(description(cluster, proposal, &verification)),
            parent_task_id: Some(epic.into()),
            priority,
            task_type: "task".into(),
            labels: Some(labels.clone()),
            category: Some("research".into()),
            validation_criteria: Some(TASK_VALIDATION.into()),
            implementation_domain: None,
        },
    )
    .await?;
    let task = read_task(filing.pool, Uuid::parse_str(&id)?).await?;
    append(
        filing.actions,
        "filed",
        json!({
            "task_id": task.id, "task_ref": task.reference(), "title": title,
            "labels": labels, "observation_ids": cluster.observation_ids,
        }),
    );
    open.push(task);
    Ok(())
}

async fn project(pool: &Pool) -> Result<Option<Uuid>, FeedbackError> {
    let client = pool.get().await?;
    let row = client.query_opt("SELECT id FROM projects WHERE name = 'gobby' AND deleted_at IS NULL ORDER BY id LIMIT 1", &[]).await?;
    row.map(|row| row.try_get(0))
        .transpose()
        .map_err(FeedbackError::from)
}

async fn open_tasks(pool: &Pool, project: Uuid) -> Result<Vec<Task>, FeedbackError> {
    let rows = pool
        .get()
        .await?
        .query(
            "SELECT id, seq_num::bigint, title, description, task_type FROM tasks
          WHERE project_id = $1 AND closed_at IS NULL ORDER BY created_at DESC, id",
            &[&project],
        )
        .await?;
    rows.iter().map(Task::from_row).collect()
}

async fn read_task(pool: &Pool, id: Uuid) -> Result<Task, FeedbackError> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT id, seq_num::bigint, title, description, task_type FROM tasks WHERE id = $1",
            &[&id],
        )
        .await?;
    Task::from_row(&row)
}

async fn append_observations(
    pool: &Pool,
    task: &mut Task,
    ids: &[String],
) -> Result<(), FeedbackError> {
    pool.fenced_transaction(None, async |tx| {
        let row = tx
            .query_opt(
                "SELECT description FROM tasks WHERE id = $1 AND closed_at IS NULL FOR UPDATE",
                &[&task.id],
            )
            .await?
            .ok_or_else(|| FeedbackError::Invalid("matched task is no longer open".into()))?;
        let current: Option<String> = row.try_get(0)?;
        let description = current.as_deref().unwrap_or_default();
        let attached = observation_ids(description);
        let new: Vec<_> = ids
            .iter()
            .map(String::as_str)
            .filter(|id| !attached.contains(id))
            .collect();
        if !new.is_empty() {
            let description = format!(
                "{}\n{ADDITIONAL} {}",
                description.trim_end(),
                new.join(", ")
            )
            .trim()
            .to_owned();
            tx.execute(
                "UPDATE tasks SET description = $2, updated_at = now() WHERE id = $1",
                &[&task.id, &description],
            )
            .await?;
            task.description = Some(description);
        } else {
            task.description = current;
        }
        Ok(())
    })
    .await
}

fn observation_ids(description: &str) -> HashSet<&str> {
    description
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key.eq_ignore_ascii_case(OBSERVATIONS.trim_end_matches(':'))
                || key.eq_ignore_ascii_case(ADDITIONAL.trim_end_matches(':')))
            .then_some(value)
        })
        .flat_map(|ids| ids.split(',').map(str::trim))
        .collect()
}

fn duplicate(task: &Task, cluster: &Cluster, title: &str) -> bool {
    if task.task_type == "epic" {
        return false;
    }
    let description = task.description.as_deref().unwrap_or_default();
    let attached = observation_ids(description);
    let theme = description
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case("Theme").then_some(value)
        })
        .unwrap_or_default();
    cluster
        .observation_ids
        .iter()
        .any(|id| attached.contains(id.as_str()))
        || similar(&cluster.theme, theme)
        || similar(title, &task.title)
}

fn normalized(input: &str) -> Vec<char> {
    input
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
        .chars()
        .collect()
}

// Longest matching contiguous blocks with the popularity filter and tie order
// used by Python's SequenceMatcher. The LIFO range order cannot change the sum.
fn similar(first: &str, second: &str) -> bool {
    let first = normalized(first);
    let second = normalized(second);
    if first.is_empty() || second.is_empty() {
        return false;
    }
    let mut positions: HashMap<char, Vec<usize>> = HashMap::new();
    for (index, &symbol) in second.iter().enumerate() {
        positions.entry(symbol).or_default().push(index);
    }
    if second.len() >= 200 {
        positions.retain(|_, offsets| offsets.len() <= second.len() / 100 + 1);
    }
    let mut pending = vec![(0, first.len(), 0, second.len())];
    let mut matched = 0;
    while let Some((alo, ahi, blo, bhi)) = pending.pop() {
        let mut best = (alo, blo, 0);
        let mut previous = HashMap::new();
        for (i, symbol) in first.iter().enumerate().take(ahi).skip(alo) {
            let mut current = HashMap::new();
            for &j in positions
                .get(symbol)
                .into_iter()
                .flatten()
                .filter(|&&j| (blo..bhi).contains(&j))
            {
                let length = 1 + j
                    .checked_sub(1)
                    .and_then(|prev| previous.get(&prev).copied())
                    .unwrap_or(0);
                current.insert(j, length);
                if length > best.2 {
                    best = (i + 1 - length, j + 1 - length, length);
                }
            }
            previous = current;
        }
        let (mut i, mut j, mut size) = best;
        while i > alo && j > blo && first[i - 1] == second[j - 1] {
            i -= 1;
            j -= 1;
            size += 1;
        }
        while i + size < ahi && j + size < bhi && first[i + size] == second[j + size] {
            size += 1;
        }
        if size > 0 {
            matched += size;
            if alo < i && blo < j {
                pending.push((alo, i, blo, j));
            }
            if i + size < ahi && j + size < bhi {
                pending.push((i + size, ahi, j + size, bhi));
            }
        }
    }
    200 * matched >= 72 * (first.len() + second.len())
}

struct Verification {
    cited: Vec<String>,
    missing: Vec<String>,
    touch: Option<String>,
}

async fn verify_paths(
    root: &Path,
    run: &store::Run,
    cluster: &Cluster,
) -> Result<Verification, FeedbackError> {
    let cited = unique_paths(&cluster.cited_paths);
    let implementation = unique_paths(&cluster.implementation_paths);
    let paths: Vec<_> = implementation
        .iter()
        .map(String::as_str)
        .filter(|path| {
            plain_path(path)
                && ["src/gobby/", "crates/", "web/src/"]
                    .iter()
                    .any(|prefix| path.starts_with(prefix))
        })
        .collect();
    let mut missing = Vec::new();
    if (!cited.is_empty() || !paths.is_empty())
        && !git(root, &["rev-parse", "--verify", "HEAD"])
            .await?
            .status
            .success()
    {
        return Err(FeedbackError::Invalid(
            "unable to verify feedback paths at HEAD".into(),
        ));
    }
    for path in &cited {
        if !plain_path(path)
            || !git(root, &["cat-file", "-e", "--", &format!("HEAD:{path}")])
                .await?
                .status
                .success()
        {
            missing.push(path.clone());
        }
    }
    let mut touch = None;
    if !paths.is_empty() {
        let mut command = vec![
            "--literal-pathspecs",
            "log",
            "-1",
            "--format=%H%x09%cI",
            "HEAD",
            "--",
        ];
        command.extend(paths);
        let output = git(root, &command).await?;
        if !output.status.success() {
            return Err(FeedbackError::Invalid(
                "unable to verify newest feedback implementation commit".into(),
            ));
        }
        if let Some((commit, timestamp)) = std::str::from_utf8(&output.stdout)
            .ok()
            .and_then(|text| text.trim().split_once('\t'))
        {
            let newest = run
                .observations
                .iter()
                .filter(|row| {
                    row["id"]
                        .as_str()
                        .is_some_and(|id| cluster.observation_ids.iter().any(|known| known == id))
                })
                .filter_map(|row| DateTime::parse_from_rfc3339(row["created_at"].as_str()?).ok())
                .max();
            if let (Some(newest), Ok(touched)) = (newest, DateTime::parse_from_rfc3339(timestamp))
                && touched > newest
            {
                touch = Some(commit.to_owned());
            }
        }
    }
    Ok(Verification {
        cited,
        missing,
        touch,
    })
}

fn unique_paths(paths: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    paths
        .iter()
        .map(|path| path.trim())
        .filter(|path| !path.is_empty() && seen.insert(*path))
        .map(str::to_owned)
        .collect()
}

fn plain_path(path: &str) -> bool {
    !path.starts_with('-')
        && !path.contains([':', '\\'])
        && !path.chars().any(char::is_control)
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

async fn git(root: &Path, arguments: &[&str]) -> Result<Output, FeedbackError> {
    let mut command = Command::new("git");
    command.current_dir(root).args(arguments).kill_on_drop(true);
    tokio::time::timeout(Duration::from_secs(15), command.output())
        .await
        .map_err(|_| FeedbackError::Invalid("feedback Git verification timed out".into()))?
        .map_err(FeedbackError::from)
}

fn description(cluster: &Cluster, proposal: &Proposal, verification: &Verification) -> String {
    use std::fmt::Write;
    let mut result = format!(
        "{}\n\nCurrent verification: {}\n\nFiled by the session-feedback review loop.\nTheme: {}\nClassification: {}\n{OBSERVATIONS} {}",
        proposal.description,
        proposal.verification_evidence,
        cluster.theme,
        cluster.classification.as_str(),
        cluster.observation_ids.join(", ")
    );
    if !verification.cited.is_empty() {
        let _ = write!(
            result,
            "\nCited repository paths: {}",
            verification.cited.join(", ")
        );
    }
    if !verification.missing.is_empty() {
        let _ = write!(
            result,
            "\nPremise verification: missing at HEAD: {}",
            verification.missing.join(", ")
        );
    }
    if let Some(commit) = &verification.touch {
        let _ = write!(
            result,
            "\nRecency check: possibly fixed by newest commit touching implementation paths: {commit}"
        );
    }
    result.trim().to_owned()
}

fn failure(cluster: &Cluster, proposal: &Value, error: &str) -> Value {
    json!({"observation_ids": cluster.observation_ids, "proposal": proposal, "error": error})
}

fn append(actions: &mut Value, key: &str, entry: Value) {
    actions[key]
        .as_array_mut()
        .expect("the action accumulator initializes every outcome list")
        .push(entry);
}
