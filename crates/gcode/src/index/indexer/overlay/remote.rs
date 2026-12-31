//! Database half of overlay indexing. File discovery and parsing belong to the node.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::num::NonZeroUsize;
use std::path::Path;
use std::time::Instant;

use postgres::Client;

use crate::cli_error::CliError;
use crate::config::{Context, ProjectIndexScope, parent_code_index_exists};
use crate::index::api;
use crate::node::{
    FileApplyOutcome, FileFacts, FileHash, IndexApplyProgress, IndexApplyRequest,
    IndexPlanResponse, ParsedFileFacts,
};

use super::super::lifecycle::{refresh_communities, refresh_project_stats};
use super::super::local_imports::{
    resolve_local_import_calls, resolve_local_import_inheritance,
    resolve_project_local_import_calls,
};
use super::super::primary::{self, ApplyOutput, RunScope};
use super::super::selector_blob::{self, HeadBlobs};
use super::super::types::{IndexOutcome, IndexTarget, OverlayIndexMetadata};
use super::{
    IndexedFileState, OverlayReconcileAction, indexed_file_states, overlay_reconcile_action,
    pinned_base_states, write_tombstone,
};

#[derive(Debug)]
pub(crate) struct InvalidBatch;

impl fmt::Display for InvalidBatch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("invalid overlay index batch")
    }
}

impl std::error::Error for InvalidBatch {}

fn validate_paths<'a>(
    paths: impl IntoIterator<Item = &'a str>,
    max_request_bytes: NonZeroUsize,
) -> Result<(), InvalidBatch> {
    let mut seen = HashSet::new();
    for path in paths {
        if path.len() > max_request_bytes.get()
            || path.contains(['\\', '\0'])
            || path.split('/').any(|part| matches!(part, "" | "." | ".."))
            || !Path::new(path).is_relative()
            || !seen.insert(path)
        {
            return Err(InvalidBatch);
        }
    }
    Ok(())
}

#[derive(Debug)]
struct Selectors {
    pinned: HashMap<String, IndexedFileState>,
    owned: HashMap<String, IndexedFileState>,
}

impl Selectors {
    fn load(conn: &mut Client, ctx: &Context) -> anyhow::Result<Self> {
        Ok(Self {
            pinned: pinned_base_states(conn, &ctx.machine_id, &ctx.project_id, None)?,
            owned: indexed_file_states(conn, &ctx.machine_id, &ctx.project_id, None)?,
        })
    }

    fn action(&self, path: &str, hash: Option<&str>, full: bool) -> OverlayReconcileAction {
        let owned = self.owned.get(path);
        if !full
            && hash.is_some()
            && owned.is_some_and(|state| Some(state.content_hash.as_str()) == hash)
        {
            return OverlayReconcileAction::Skip;
        }
        overlay_reconcile_action(
            hash.is_some(),
            hash,
            self.pinned.get(path),
            owned,
            hash.is_some(),
        )
    }
}

pub(crate) fn plan_overlay(
    conn: &mut Client,
    ctx: &Context,
    full: bool,
    present: &[FileHash],
    max_request_bytes: NonZeroUsize,
) -> anyhow::Result<IndexPlanResponse> {
    validate_paths(
        present.iter().map(|file| file.path.as_str()),
        max_request_bytes,
    )?;
    let ProjectIndexScope::Overlay {
        parent_project_id, ..
    } = &ctx.index_scope
    else {
        anyhow::bail!("overlay plan requires an overlay project context");
    };
    let parent_indexed = parent_code_index_exists(conn, parent_project_id, &ctx.machine_id)?;
    let mut parse = Vec::new();
    if parent_indexed {
        let selectors = Selectors::load(conn, ctx)?;
        for file in present {
            if selectors.action(&file.path, Some(&file.content_hash), full)
                == OverlayReconcileAction::Index
                && (full
                    || !api::file_state::facts_adoptable(
                        conn,
                        &ctx.project_id,
                        &file.path,
                        &file.content_hash,
                    )?)
            {
                parse.push(file.path.clone());
            }
        }
    }
    Ok(IndexPlanResponse {
        parse,
        parent_indexed: Some(parent_indexed),
    })
}

pub(crate) fn apply_overlay(
    conn: &mut Client,
    ctx: &Context,
    request: &IndexApplyRequest,
    max_request_bytes: NonZeroUsize,
) -> anyhow::Result<ApplyOutput> {
    let started = Instant::now();
    let ProjectIndexScope::Overlay {
        parent_project_id,
        parent_root,
        overlay_root,
        ..
    } = &ctx.index_scope
    else {
        anyhow::bail!("overlay apply requires an overlay project context");
    };
    if !parent_code_index_exists(conn, parent_project_id, &ctx.machine_id)? {
        return Err(
            CliError::parent_index_required(parent_root, parent_project_id, overlay_root).into(),
        );
    }
    let batch = request.final_batch.as_ref();
    let root = ctx.project_root.as_path();
    let filter = request.path_filter.as_deref().map(Path::new);
    let relative_filter = filter
        .map(|filter| {
            if filter.is_absolute() {
                filter.strip_prefix(root).map_err(|_| InvalidBatch)
            } else {
                Ok(filter)
            }
        })
        .transpose()?;
    if let Some(filter) = relative_filter
        && filter != Path::new("")
        && filter != Path::new(".")
    {
        validate_paths([filter.to_str().ok_or(InvalidBatch)?], max_request_bytes)?;
    }
    let in_scope = |path: &str| {
        relative_filter
            .is_none_or(|filter| Path::new(path).starts_with(filter) || filter == Path::new("."))
    };
    validate_paths(
        request.files.iter().map(|file| file.path.as_str()),
        max_request_bytes,
    )?;
    if request.files.iter().any(|file| !in_scope(&file.path)) {
        return Err(InvalidBatch.into());
    }
    let listed: HashSet<&str> = batch
        .into_iter()
        .flat_map(|batch| batch.indexed_paths.iter().map(String::as_str))
        .collect();
    let present: HashMap<&str, &FileHash> = batch
        .into_iter()
        .flat_map(|batch| batch.present.iter().map(|file| (file.path.as_str(), file)))
        .collect();
    if let Some(batch) = batch {
        validate_paths(
            batch.present.iter().map(|file| file.path.as_str()),
            max_request_bytes,
        )?;
        validate_paths(
            batch.indexed_paths.iter().map(String::as_str),
            max_request_bytes,
        )?;
        if present.keys().any(|path| !in_scope(path))
            || listed.iter().any(|path| !present.contains_key(path))
            || request.files.iter().any(|file| {
                let path = file.path.as_str();
                if matches!(file.facts, FileFacts::Absent) {
                    return present.contains_key(path);
                }
                facts_hash(&file.facts).is_some_and(|hash| {
                    !listed.contains(path)
                        || !present
                            .get(path)
                            .is_some_and(|announced| announced.content_hash == hash)
                })
            })
        {
            return Err(InvalidBatch.into());
        }
    }

    let machine_id = ctx.machine_id.as_str();
    let project_id = ctx.project_id.as_str();
    let selectors = Selectors::load(conn, ctx)?;
    ctx.write_index(conn, |tx| {
        api::upsert_project_seed(
            tx,
            machine_id,
            project_id,
            root,
            api::IndexWriteMode::Overlay,
        )
    })?;
    // Partial outcomes are useful to the node for reporting. A replay of those counters
    // carries no authority to retain selectors or schedule follow-up writes on the hub.
    let mut progress = IndexApplyProgress::new();
    for file in &request.files {
        let result = apply_parsed_input(conn, ctx, &selectors, file, request.full)?;
        progress.insert(file.path.clone(), result);
    }
    let Some(batch) = batch else {
        return Ok(ApplyOutput {
            partial: Some(progress),
            ..Default::default()
        });
    };

    // Earlier requests may have run under an older snapshot. Recheck the active selector
    // before treating their reported writes as complete.
    let selectors = Selectors::load(conn, ctx)?;
    let mut reparse = Vec::new();
    let mut finish = Vec::new();
    let removed: HashSet<_> = request
        .files
        .iter()
        .filter_map(|file| matches!(file.facts, FileFacts::Removed).then_some(file.path.as_str()))
        .collect();
    for file in &batch.present {
        let path = file.path.as_str();
        // Discovery can hash a present file before parsing declines it. The explicit
        // marker describes the newer observation, so reconcile it below as non-indexable.
        if removed.contains(path) {
            continue;
        }
        let hash = file.content_hash.as_str();
        let action = selectors.action(path, Some(hash), request.full);
        let current = selectors
            .owned
            .get(path)
            .is_some_and(|state| state.content_hash == hash);
        if progress.get(path).is_some_and(|result| result.retain_state) {
            continue;
        }
        if action != OverlayReconcileAction::Inherit && current && listed.contains(path) {
            progress
                .entry(file.path.clone())
                .or_insert_with(|| FileApplyOutcome {
                    indexed_files: 1,
                    ..Default::default()
                });
            if request.full
                || progress
                    .get(path)
                    .is_some_and(|result| result.indexed_files > 0)
            {
                continue;
            }
        }
        if action == OverlayReconcileAction::Index
            && (request.full || !api::file_state::facts_adoptable(conn, project_id, path, hash)?)
        {
            reparse.push(file.path.clone());
        } else {
            finish.push((file, action));
        }
    }
    if !reparse.is_empty() {
        return Ok(ApplyOutput {
            reparse,
            partial: Some(progress),
            ..Default::default()
        });
    }

    let reconciles_project =
        RunScope::from_path_filter(request.path_filter.as_deref()).reconciles_project();
    let handled_now: HashSet<_> = request
        .files
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    // Keep selector removal with finalization. A partial batch or a pass that still
    // needs a reparse cannot retire a projection from a completed run's outcome.
    for file in &request.files {
        let path = file.path.as_str();
        let action = match file.facts {
            FileFacts::Absent => selectors.action(path, None, request.full),
            FileFacts::Removed => overlay_reconcile_action(
                true,
                None,
                selectors.pinned.get(path),
                selectors.owned.get(path),
                false,
            ),
            _ => continue,
        };
        progress.insert(
            file.path.clone(),
            apply_selector(conn, ctx, &selectors, path, action)?,
        );
    }
    let absent: BTreeSet<_> = selectors
        .pinned
        .keys()
        .chain(selectors.owned.keys())
        .filter(|path| {
            !present.contains_key(path.as_str())
                && !handled_now.contains(path.as_str())
                && in_scope(path)
        })
        .collect();
    for path in absent {
        let action = selectors.action(path, None, request.full);
        progress.insert(
            path.clone(),
            apply_selector(conn, ctx, &selectors, path, action)?,
        );
    }
    let mut adopted = Vec::new();
    for (file, action) in finish {
        let mut result = apply_selector(conn, ctx, &selectors, &file.path, action)?;
        if action == OverlayReconcileAction::Index {
            ctx.write_index(conn, |tx| {
                anyhow::ensure!(
                    api::file_state::adopt_file_state(
                        tx,
                        machine_id,
                        project_id,
                        &file.path,
                        &file.content_hash,
                        root,
                        api::IndexWriteMode::Overlay
                    )?,
                    "{} lost its adoptable facts under the project lock",
                    file.path
                );
                selector_blob::record_selector_blob(
                    tx,
                    machine_id,
                    project_id,
                    &file.path,
                    &file.content_hash,
                    file.git_blob.as_deref(),
                )
            })?;
            adopted.push(file.path.clone());
            result.skipped_files = 1;
        } else if action == OverlayReconcileAction::Skip
            && selectors
                .owned
                .get(&file.path)
                .is_some_and(|state| state.git_blob_id != file.git_blob)
        {
            ctx.write_index(conn, |tx| {
                selector_blob::record_selector_blob(
                    tx,
                    machine_id,
                    project_id,
                    &file.path,
                    &file.content_hash,
                    file.git_blob.as_deref(),
                )
            })?;
        }
        if let Some(prior) = progress.get(&file.path) {
            result.deselected |= prior.deselected;
        }
        progress.insert(file.path.clone(), result);
    }

    let mut outcome = IndexOutcome::new(project_id);
    outcome.overlay = Some(OverlayIndexMetadata {
        overlay_project_id: project_id.to_string(),
        overlay_root: overlay_root.to_string_lossy().into_owned(),
        parent_project_id: parent_project_id.clone(),
        parent_root: parent_root.to_string_lossy().into_owned(),
    });
    outcome.scanned_files = batch.scanned_files;
    outcome.set_unsupported_file_types(batch.unsupported_file_types.clone());
    for (path, result) in progress {
        outcome.indexed_files += result.indexed_files;
        outcome.skipped_files += result.skipped_files;
        outcome.symbols_indexed += result.symbols_indexed;
        outcome.imports_indexed += result.imports_indexed;
        outcome.calls_indexed += result.calls_indexed;
        outcome.unresolved_targets_indexed += result.unresolved_targets_indexed;
        outcome.chunks_indexed += result.chunks_indexed;
        outcome.tombstones_indexed += result.tombstones_indexed;
        if result.deselected {
            outcome.deselected_paths.push(path.clone());
        }
        if result.indexed_files > 0 {
            outcome.indexed_file_paths.push(path);
        }
    }
    let lease = ctx.index_lease.as_ref();
    if reconciles_project {
        resolve_project_local_import_calls(conn, lease, project_id, machine_id, None)?;
    } else {
        resolve_local_import_calls(
            conn,
            lease,
            project_id,
            machine_id,
            &outcome.indexed_file_paths,
            None,
        )?;
    }
    let mut trigger_paths = outcome.indexed_file_paths.clone();
    trigger_paths.extend(adopted.iter().cloned());
    outcome.record_promotion_owners(resolve_local_import_inheritance(
        conn,
        lease,
        project_id,
        machine_id,
        &trigger_paths,
    )?);
    outcome.durations.indexing_ms = started.elapsed().as_millis() as u64;
    let stats_started = Instant::now();
    refresh_project_stats(
        conn,
        machine_id,
        IndexTarget {
            lease,
            project_id,
            root_path: root,
            mode: api::IndexWriteMode::Overlay,
            head_blobs: &HeadBlobs::default(),
            machine_id,
        },
        outcome.durations.indexing_ms,
        reconciles_project.then_some(batch.eligible_files),
        None,
        reconciles_project,
    )?;
    outcome.durations.stats_ms = stats_started.elapsed().as_millis() as u64;
    outcome.durations.total_ms = started.elapsed().as_millis() as u64;
    refresh_communities(conn, ctx, &mut outcome);
    Ok(ApplyOutput {
        adopted,
        outcome: Some(outcome),
        ..Default::default()
    })
}

fn facts_hash(facts: &FileFacts) -> Option<&str> {
    match facts {
        FileFacts::Parsed { content_hash, .. } | FileFacts::ContentOnly { content_hash, .. } => {
            Some(content_hash)
        }
        _ => None,
    }
}

fn apply_parsed_input(
    conn: &mut Client,
    ctx: &Context,
    selectors: &Selectors,
    file: &ParsedFileFacts,
    full: bool,
) -> anyhow::Result<FileApplyOutcome> {
    if matches!(file.facts, FileFacts::Unhashed | FileFacts::Skipped) {
        return Ok(FileApplyOutcome {
            retain_state: true,
            skipped_files: usize::from(matches!(file.facts, FileFacts::Skipped)),
            ..Default::default()
        });
    }
    if !facts_hash(&file.facts).is_some_and(|hash| {
        selectors.action(&file.path, Some(hash), full) == OverlayReconcileAction::Index
    }) {
        return Ok(FileApplyOutcome::default());
    }
    let mut outcome = IndexOutcome::new(&ctx.project_id);
    primary::apply_file(conn, ctx, file, api::IndexWriteMode::Overlay, &mut outcome)?;
    Ok(FileApplyOutcome {
        indexed_files: outcome.indexed_files,
        skipped_files: outcome.skipped_files,
        symbols_indexed: outcome.symbols_indexed,
        imports_indexed: outcome.imports_indexed,
        calls_indexed: outcome.calls_indexed,
        unresolved_targets_indexed: outcome.unresolved_targets_indexed,
        chunks_indexed: outcome.chunks_indexed,
        ..Default::default()
    })
}

fn apply_selector(
    conn: &mut Client,
    ctx: &Context,
    selectors: &Selectors,
    path: &str,
    action: OverlayReconcileAction,
) -> anyhow::Result<FileApplyOutcome> {
    let mut result = FileApplyOutcome::default();
    let machine_id = ctx.machine_id.as_str();
    let project_id = ctx.project_id.as_str();
    let root = ctx.project_root.as_path();
    match action {
        OverlayReconcileAction::Inherit | OverlayReconcileAction::DeleteOverlay => {
            ctx.write_index(conn, |tx| {
                api::file_state::delete_file_state(
                    tx,
                    machine_id,
                    project_id,
                    path,
                    root,
                    api::IndexWriteMode::Overlay,
                )
            })?;
            result.deselected = true;
            result.skipped_files = usize::from(action == OverlayReconcileAction::Inherit);
        }
        OverlayReconcileAction::Tombstone => {
            write_tombstone(
                conn,
                ctx.index_lease.as_ref(),
                machine_id,
                project_id,
                root,
                path,
            )?;
            result.tombstones_indexed = 1;
            result.deselected = selectors.owned.contains_key(path);
        }
        OverlayReconcileAction::Skip => result.skipped_files = 1,
        OverlayReconcileAction::Index => {}
    }
    Ok(result)
}
