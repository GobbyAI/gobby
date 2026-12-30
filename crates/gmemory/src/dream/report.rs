use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fmt::Write as _,
    fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
};

use chrono::{DateTime, Local};
use gobby_core::{
    files_home::held_folder::HeldFolder,
    postgres_pool::{FenceCapture, Pool, TransactionError},
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{DreamRun, DreamStore, DreamStoreError, store::RUN_COLUMNS};

#[cfg(test)]
#[path = "report/tests.rs"]
mod tests;

pub(super) type ReportRoots = BTreeMap<Uuid, PathBuf>;

pub(super) async fn publish(store: &DreamStore, run: &mut DreamRun, roots: &ReportRoots) {
    let Some(root) = run.project_id.and_then(|id| roots.get(&id)) else {
        return;
    };
    if publish_to_root(store, run, root).await.is_err() {
        tracing::warn!(target: "gobby.memory", "Could not publish dream report for {}", run.id);
    }
}

async fn publish_to_root(
    store: &DreamStore,
    run: &mut DreamRun,
    root: &Path,
) -> Result<(), DreamStoreError> {
    let pool = &store.pool;
    let capture = match FenceCapture::current_for(pool) {
        Some(capture) => capture,
        None if FenceCapture::current().is_some() => {
            return Err(TransactionError::Unfenced.into());
        }
        None => pool.capture_fence(),
    };
    capture
        .clone()
        .scope(publish_captured(store, run, root, capture))
        .await
}

async fn publish_captured(
    store: &DreamStore,
    run: &mut DreamRun,
    root: &Path,
    capture: FenceCapture,
) -> Result<(), DreamStoreError> {
    let content = render(store, run).await?;
    // Check before creating directories. Staging can outlive this caller and the lease.
    store
        .pool
        .fenced_transaction(None, async |_| Ok::<_, DreamStoreError>(()))
        .await?;
    let root = root.to_owned();
    let dry_run = run.dry_run;
    let day = DateTime::<Local>::from(run.created_at)
        .format("%Y%m%d")
        .to_string();
    let pool = store.pool.clone();
    let publish = match tokio::task::spawn_blocking(move || {
        write_report(&pool, capture, &root, dry_run, &day, &content)
    })
    .await
    {
        Ok(result) => result?,
        Err(error) => Err(io::Error::other(error)),
    };
    let (key, remove, value) = match publish {
        Ok(path) => (
            "report_path",
            "summary_file_error",
            json!(path.to_string_lossy()),
        ),
        Err(_) => (
            "summary_file_error",
            "report_path",
            json!("dream summary could not be written"),
        ),
    };
    let encoded = value.to_string();
    store
        .pool
        .fenced_transaction(None, async |tx| {
            tx.execute(
                "UPDATE memory_dream_runs SET summary =
                (COALESCE(summary, '{}'::jsonb) - $2::text)
                || jsonb_build_object($3::text, $4::text::jsonb),
                updated_at = now() WHERE id = $1 AND status = $5",
                &[&run.id, &remove, &key, &encoded, &run.status],
            )
            .await
        })
        .await?;
    let summary = run.summary.get_or_insert_with(|| json!({}));
    if let Some(summary) = summary.as_object_mut() {
        summary.remove(remove);
        summary.insert(key.to_owned(), value);
    }
    Ok(())
}

fn write_report(
    pool: &Pool,
    capture: FenceCapture,
    root: &Path,
    dry_run: bool,
    day: &str,
    content: &str,
) -> Result<io::Result<PathBuf>, TransactionError> {
    let stage = match stage_report(root, dry_run, day, content) {
        Ok(stage) => stage,
        Err(error) => return Ok(Err(error)),
    };
    let target = stage.directory.join(&stage.filename);
    #[cfg(test)]
    let _finished = tests::pause(&target, tests::Point::Staged);
    // The blocking worker owns the transaction and the rename even after cancellation.
    let written = tokio::runtime::Handle::current().block_on(capture.clone().scope(
        pool.fenced_transaction(None, async |_| {
            let current_parent = match HeldFolder::hold(&stage.directory) {
                Ok(parent) => parent,
                Err(error) => return Ok(Err(io::Error::other(error))),
            };
            capture.with_current_binding(pool, || {
                #[cfg(test)]
                let _renaming = tests::pause(&target, tests::Point::Renaming);
                stage
                    .parent
                    .replace_staged_file(
                        &current_parent,
                        OsStr::new(&stage.temporary),
                        OsStr::new(&stage.filename),
                    )
                    .map_err(io::Error::other)
            })
        }),
    ));
    if !matches!(written, Ok(Ok(()))) {
        let _ = stage.parent.remove(OsStr::new(&stage.temporary));
    }
    written.map(|result| result.map(|()| target))
}

struct StagedReport {
    directory: PathBuf,
    parent: HeldFolder,
    temporary: String,
    filename: String,
}

fn stage_report(root: &Path, dry_run: bool, day: &str, content: &str) -> io::Result<StagedReport> {
    let mut directory = fs::canonicalize(root)?;
    let parts = [".gobby", "reports", "dream"];
    for part in parts.into_iter().chain(dry_run.then_some("dry-run")) {
        directory.push(part);
        match fs::create_dir(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        if !fs::symlink_metadata(&directory)?.file_type().is_dir() {
            return Err(io::Error::other(
                "dream report destination is not a directory",
            ));
        }
    }
    let parent = HeldFolder::hold(&directory).map_err(io::Error::other)?;
    let temporary = format!(".dream-{}.tmp", Uuid::new_v4());
    let name = OsStr::new(&temporary);
    let mut file = parent.create(name).map_err(io::Error::other)?;
    let written = file
        .write_all(content.as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = written {
        let _ = parent.remove(name);
        return Err(error);
    }
    Ok(StagedReport {
        directory,
        parent,
        temporary,
        filename: format!("gobby-dream-{day}.md"),
    })
}

async fn daily_runs(store: &DreamStore, run: &DreamRun) -> Result<Vec<DreamRun>, DreamStoreError> {
    let query = format!(
        "SELECT {RUN_COLUMNS} FROM memory_dream_runs
         WHERE project_id IS NOT DISTINCT FROM $1 AND dry_run = $2
           AND created_at BETWEEN $3::timestamptz - interval '2 days' AND $3::timestamptz + interval '2 days'
           AND options ->> 'aggregate' IS DISTINCT FROM 'true'
           AND NOT COALESCE(summary ? 'scope_summaries', false)
         ORDER BY created_at, id"
    );
    let rows = store
        .pool
        .get()
        .await?
        .query(&query, &[&run.project_id, &run.dry_run, &run.created_at])
        .await?;
    let day = DateTime::<Local>::from(run.created_at).date_naive();
    let mut runs = Vec::new();
    for row in &rows {
        let candidate = DreamRun::decode(row)?;
        let same_scope = candidate.options["global_only"].as_bool().unwrap_or(false)
            == run.options["global_only"].as_bool().unwrap_or(false)
            && (run.project_id.is_none()
                || (candidate.options["include_global"] == true)
                    == (run.options["include_global"] == true));
        if same_scope && DateTime::<Local>::from(candidate.created_at).date_naive() == day {
            runs.push(candidate);
        }
    }
    Ok(runs)
}

pub(super) async fn previous_narrative(store: &DreamStore, run: &DreamRun) -> Option<String> {
    match daily_runs(store, run).await {
        Ok(runs) => earlier_narrative(&runs, run).map(str::to_owned),
        Err(_) => {
            tracing::warn!(target: "gobby.memory", "Could not read dream report history for {}", run.id);
            None
        }
    }
}

fn narrative(run: &DreamRun) -> Option<&str> {
    run.summary
        .as_ref()?
        .get("narrative")?
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn earlier_narrative<'a>(runs: &'a [DreamRun], run: &DreamRun) -> Option<&'a str> {
    runs.iter()
        .rev()
        .filter(|other| (other.created_at, other.id) < (run.created_at, run.id))
        .find_map(narrative)
}

pub(super) async fn render(store: &DreamStore, run: &DreamRun) -> Result<String, DreamStoreError> {
    let mut previous = daily_runs(store, run).await?;
    previous.retain(|other| other.id != run.id);
    let project = run
        .project_id
        .map_or_else(|| "None".to_owned(), |id| id.to_string());
    let date = DateTime::<Local>::from(run.created_at).date_naive();
    let synthesis = narrative(run)
        .or_else(|| earlier_narrative(&previous, run))
        .unwrap_or("No narrative recorded.");
    let mut output = format!("# Dream — {date}\n\nProject: {project}\n\n");
    if run.dry_run {
        output.push_str("**Dry run: proposed decisions only; no mutations applied.**\n\n");
    }
    let _ = writeln!(output, "## Synthesis\n\n{synthesis}\n");
    let runs = previous.iter().chain(std::iter::once(run));
    let mut totals = [0_u64; 4];
    let mut proposals = BTreeMap::<&str, u64>::new();
    for entry in runs.clone() {
        if let Some(summary) = &entry.summary {
            for (total, key) in totals
                .iter_mut()
                .zip(["mutations", "noops", "skipped", "errors"])
            {
                *total = total.saturating_add(summary[key].as_u64().unwrap_or_default());
            }
            if let Some(counts) = summary["proposed_actions"].as_object() {
                for (action, count) in counts {
                    let total = proposals.entry(action).or_default();
                    *total = total.saturating_add(count.as_u64().unwrap_or_default());
                }
            }
        }
    }
    let [mutations, noops, skipped, errors] = totals;
    let actions = if proposals.is_empty() {
        "none".into()
    } else {
        proposals
            .iter()
            .map(|(action, count)| format!("{action}: {count}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let _ = writeln!(
        output,
        "## Recorded outcomes\n\nmutations: {mutations}, noops: {noops}, skipped: {skipped}, errors: {errors}\n\nProposed actions: {actions}\n\n## Decisions and evidence\n"
    );
    for entry in runs.clone() {
        append_evidence(store, entry, &mut output).await?;
    }
    output.push_str("\n## Run coverage and limitations\n\n");
    for entry in runs.clone() {
        let _ = writeln!(output, "- `{}`: {}", entry.id, entry.status);
    }
    for entry in runs {
        if entry.error.is_some() {
            let _ = writeln!(
                output,
                "- Run `{}` ({}): dream run recorded an error.",
                entry.id, entry.status
            );
        }
    }
    Ok(output)
}

async fn append_evidence(
    store: &DreamStore,
    run: &DreamRun,
    output: &mut String,
) -> Result<(), DreamStoreError> {
    let mut offset = 0;
    loop {
        let page = store.decision_page(run.id, offset, 100).await?;
        if page["historical_rationale_missing"] == true {
            let _ = writeln!(
                output,
                "- Run `{}`: detailed decision rationale is unavailable.",
                run.id
            );
            return Ok(());
        }
        if let Some(decisions) = page["decisions"].as_array() {
            for decision in decisions {
                write_decision(output, decision);
            }
        }
        let Some(next) = page["next_offset"].as_i64() else {
            return Ok(());
        };
        offset = next;
    }
}

fn write_decision(output: &mut String, decision: &Value) {
    let action = &decision["effective_action"];
    let outcome = &decision["outcome"];
    let id = decision["id"].as_str().unwrap_or("?");
    let memory = action["memory_id"].as_str().unwrap_or("?");
    let kind = action["action"].as_str().unwrap_or("?");
    let status = decision["status"].as_str().unwrap_or("?");
    let reason = action["reason"].as_str().unwrap_or("No reason recorded.");
    let mutations = outcome["mutations"].as_u64().unwrap_or_default();
    let _ = write!(
        output,
        "- `{id}` — memory `{memory}`: {kind} / {status}. {reason} Recorded mutations: {mutations}."
    );
    if let Some(reason) = outcome["reason"].as_str() {
        let _ = write!(output, " Outcome: {reason}");
    }
    if !outcome["error"].is_null() {
        output.push_str(" Error: dream action failed.");
    }
    if let Some(snapshot) = decision["snapshot_id"].as_str() {
        let _ = write!(output, " Snapshot: `{snapshot}`.");
    }
    output.push('\n');
}

#[cfg(test)]
mod fence_tests {
    use super::*;
    use crate::fence_tests::{Fixture, PROJECT};

    #[tokio::test]
    async fn publish_to_root() {
        let fixture = Fixture::new().await;
        let store = DreamStore::new(fixture.pool.clone());
        let id = store
            .start_child(Some(PROJECT), false, &json!({}))
            .await
            .unwrap();
        store
            .finish_run(id, super::super::RunEnding::Completed, &json!({}), None)
            .await
            .unwrap();
        let root = std::env::temp_dir().join(id.to_string());
        fs::create_dir(&root).unwrap();
        let summary = fixture
            .check("SELECT summary::text FROM memory_dream_runs", async || {
                let mut run = store.get(id).await.unwrap().unwrap();
                let _ = super::publish_to_root(&store, &mut run, &root).await;
            })
            .await;
        assert!(summary.contains("report_path"));
        fs::remove_dir_all(root).unwrap();
    }
}
