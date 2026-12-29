//! Checkout selection and transaction boundaries for the plan registry.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_core::mcp::{LauncherScope, ToolCaller, ToolContext, ToolError};
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_plans::completed_sections::LandingRoots;
use gobby_plans::coverage::{
    ManifestError, coverage_tasks, evaluate_coverage, publish_coverage, remove_coverage,
};
use gobby_plans::document::{
    PlanKind, collect_draft_manifest, collect_section_details, collect_section_outline,
    compute_fence_mask, decode_plan, resolve_plan_identity,
};
use gobby_plans::guarded_files::{ArchiveMove, FileError, PlanFolder};
use gobby_plans::plan_answer::{PlanFileOutcome, plan_answer};
use gobby_plans::plan_validation::{
    PlanCompletionOutcome, PlanValidationOptions, validate_plan_through_completion,
};
use gobby_plans::registry::{self, PlanReadError, PlanRecord, Registration, RegistrationError};
use gobby_plans::symbol_targets::{ContextValue, HubSymbolIndex, ProjectContext};
use gobby_plans::validation::{PlanStructureError, validate_implementation_structure};
use gobby_tasks::git::{registered_overlay_in, require_root_in};
use gobby_tasks::refs::{ScopedRefResolution, resolve_task_reference_with};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{PROJECT_FORMS, Verb};

#[derive(Debug, thiserror::Error)]
pub(super) enum Refusal {
    #[error(transparent)]
    Database(#[from] TransactionError),
    #[error("plan ref must not be blank")]
    BlankRef,
    #[error("plan not found: {0}")]
    Missing(String),
    #[error("Project not found: {0}; pass a {PROJECT_FORMS}")]
    InvalidProject(String),
    #[error("project is required")]
    ProjectRequired,
    #[error("no machine is available for the project checkout")]
    MachineRequired,
    #[error("the authenticated caller does not own the checkout machine")]
    MachineOwnerRequired,
    #[error("the registry row changed before publication")]
    Changed,
    #[error(transparent)]
    Registration(#[from] RegistrationError),
    #[error(transparent)]
    Files(#[from] FileError),
    #[error(transparent)]
    Manifest(#[from] ManifestError),
    #[error("{0}")]
    Invalid(String),
    #[error("the plan operation could not finish")]
    Worker,
}

impl From<PlanReadError> for Refusal {
    fn from(error: PlanReadError) -> Self {
        match error {
            PlanReadError::BlankRef => Self::BlankRef,
            PlanReadError::Database(error) => Self::Database(error),
        }
    }
}

impl From<postgres::Error> for Refusal {
    fn from(error: postgres::Error) -> Self {
        Self::Database(error.into())
    }
}

impl Refusal {
    fn message(&self) -> String {
        match self {
            Self::Database(_) | Self::Registration(RegistrationError::Database(_)) => {
                "the plan database operation was refused".to_owned()
            }
            refusal => refusal.to_string(),
        }
    }

    fn answer(&self, verb: Verb) -> Value {
        let code = match self {
            Self::BlankRef => "invalid_ref",
            Self::Missing(_) => "plan_not_found",
            Self::MachineOwnerRequired => "forbidden",
            Self::InvalidProject(_) if !matches!(verb, Verb::Create) => "invalid_project",
            _ => verb.default_error(),
        };
        json!({"ok": false, "error": code, "message": self.message()})
    }
}

pub(super) async fn dispatch(
    pool: Arc<Pool>,
    verb: Verb,
    context: ToolContext,
    args: Value,
    max_plan_bytes: u64,
) -> Result<Value, ToolError> {
    if matches!(verb, Verb::Validate) {
        return Ok(validate(
            pool,
            context,
            text(&args, "plan_file").unwrap_or_default(),
            max_plan_bytes,
        )
        .await);
    }
    let result = if verb.is_write() {
        // An admitted write must settle an archive move and any compensation even if its
        // caller stops waiting for the answer.
        tokio::spawn(async move { write(&pool, verb, &context, &args, max_plan_bytes).await })
            .await
            .unwrap_or(Err(Refusal::Worker))
    } else {
        pool.read_snapshot(async |tx| read(tx, verb, &context, &args).await)
            .await
    };
    Ok(result.unwrap_or_else(|refusal| refusal.answer(verb)))
}

fn text<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

async fn read(
    tx: &Transaction<'_>,
    verb: Verb,
    context: &ToolContext,
    args: &Value,
) -> Result<Value, Refusal> {
    require_owned_machine(tx, context).await?;
    let project = resolve_project(tx, text(args, "project"), context).await?;
    if matches!(verb, Verb::List) {
        let plans: Vec<_> =
            registry::list_plans(tx, text(args, "state"), text(args, "plan_kind"), project)
                .await?
                .iter()
                .map(PlanRecord::answer)
                .collect();
        return Ok(json!({"ok": true, "count": plans.len(), "plans": plans}));
    }
    let reference = text(args, "plan_id_or_ref").unwrap_or_default();
    let record = registry::get_plan(tx, reference, project).await?;
    if record.is_none() && args["required"] != false {
        return Err(Refusal::Missing(reference.to_owned()));
    }
    Ok(json!({"ok": true, "plan": record.as_ref().map(PlanRecord::answer)}))
}

async fn require_owned_machine(tx: &Transaction<'_>, context: &ToolContext) -> Result<(), Refusal> {
    let user = match context.caller.as_ref() {
        Some(ToolCaller::ApiKey { user_id } | ToolCaller::Browser { user_id }) => user_id,
        Some(
            ToolCaller::Session {
                user_id: Some(user_id),
                ..
            }
            | ToolCaller::Agent {
                user_id: Some(user_id),
                ..
            }
            | ToolCaller::DaemonOwned {
                launcher:
                    LauncherScope::Bound {
                        user_id: Some(user_id),
                        ..
                    },
            },
        ) => user_id,
        _ => return Err(Refusal::MachineOwnerRequired),
    };
    let machine = context
        .machine_id
        .as_deref()
        .ok_or(Refusal::MachineRequired)?;
    let owned: bool = tx
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM machines WHERE id::text = $1 AND owner_user_id::text = $2)",
            &[&machine, user],
        )
        .await?
        .try_get(0)?;
    if !owned {
        return Err(Refusal::MachineOwnerRequired);
    }
    Ok(())
}

pub(super) async fn resolve_project(
    tx: &Transaction<'_>,
    selector: Option<&str>,
    context: &ToolContext,
) -> Result<Option<Uuid>, Refusal> {
    let Some(selector) = selector.filter(|name| !name.is_empty()) else {
        return Ok(context
            .project_id
            .as_deref()
            .and_then(|id| Uuid::parse_str(id).ok()));
    };
    let row = if Path::new(selector).is_absolute() {
        let machine = context
            .machine_id
            .as_deref()
            .ok_or(Refusal::MachineRequired)?;
        let names = spellings(selector).await?;
        tx.query_opt(
            "SELECT project_id FROM project_checkouts
              WHERE machine_id::text = $1 AND root_path = ANY($2)
             UNION SELECT project_id FROM worktrees
              WHERE machine_id::text = $1 AND worktree_path = ANY($2)
             UNION SELECT project_id FROM clones
              WHERE machine_id::text = $1 AND clone_path = ANY($2)",
            &[&machine, &names],
        )
        .await?
    } else {
        tx.query_opt(
            "SELECT id FROM projects WHERE id::text = $1 OR name = $1
             ORDER BY (id::text = $1) DESC, id LIMIT 1",
            &[&selector],
        )
        .await?
    };
    let id = row.map(|row| row.try_get(0)).transpose()?;
    id.map(Some)
        .ok_or_else(|| Refusal::InvalidProject(selector.to_owned()))
}

async fn spellings(given: &str) -> Result<Vec<String>, Refusal> {
    let raw = given.to_owned();
    blocking(move || {
        let canonical = std::fs::canonicalize(&raw).ok();
        let mut paths = vec![raw];
        if let Some(path) = canonical.and_then(|path| path.into_os_string().into_string().ok())
            && path != paths[0]
        {
            paths.push(path);
        }
        Ok(paths)
    })
    .await
}

pub(super) async fn checkout(
    tx: &Transaction<'_>,
    context: &ToolContext,
    project: Uuid,
    selector: Option<&str>,
) -> Result<PathBuf, Refusal> {
    let machine = context
        .machine_id
        .as_deref()
        .ok_or(Refusal::MachineRequired)?;
    let project = project.to_string();
    let primary = require_root_in(tx, &project, machine).await?;
    if let Some(path) = selector.filter(|path| Path::new(path).is_absolute()) {
        let paths = spellings(path).await?;
        if let Ok(root) = &primary
            && paths.contains(root)
        {
            return Ok(PathBuf::from(root));
        }
        return registered_overlay_in(tx, machine, &project, path)
            .await?
            .map(PathBuf::from)
            .ok_or_else(|| Refusal::InvalidProject(path.to_owned()));
    }
    primary
        .map(PathBuf::from)
        .map_err(|error| Refusal::Invalid(error.message(&project, machine)))
}

async fn guarded_folder(
    tx: &Transaction<'_>,
    context: &ToolContext,
    project: Uuid,
    overlay: Option<&str>,
    max_plan_bytes: u64,
) -> Result<Arc<PlanFolder>, Refusal> {
    let root = checkout(tx, context, project, overlay).await?;
    blocking(move || {
        Ok(Arc::new(PlanFolder::open_with_limit(
            root,
            &project.to_string(),
            max_plan_bytes,
        )?))
    })
    .await
}

async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, Refusal> + Send + 'static,
) -> Result<T, Refusal> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|_| Refusal::Worker)?
}

struct PlanInput {
    folder: Arc<PlanFolder>,
    path: PathBuf,
    bytes: Arc<[u8]>,
}

impl PlanInput {
    async fn load(folder: Arc<PlanFolder>, path: &str) -> Result<Self, Refusal> {
        let path = folder.relative(Path::new(path))?;
        blocking(move || {
            let bytes = folder.read(&path)?.into();
            Ok(Self {
                folder,
                path,
                bytes,
            })
        })
        .await
    }

    async fn draft_hash(&self, kind: &str) -> Result<String, Refusal> {
        let kind = if kind == "strategy" {
            PlanKind::Strategy
        } else {
            PlanKind::Implementation
        };
        let path = self.folder.absolute(&self.path);
        let bytes = Arc::clone(&self.bytes);
        blocking(move || {
            let source = decode_plan(&bytes)
                .map_err(|error| structure_refusal(&path, &[PlanStructureError::Decode(error)]))?;
            let outline = collect_section_outline(&source.lines, kind);
            let details = collect_section_details(&source.lines, kind);
            let identity = resolve_plan_identity(&path, &source.lines, None, kind);
            let manifest = collect_draft_manifest(&source.lines, kind);
            let mut errors = Vec::new();
            if let (_, Some(line)) = compute_fence_mask(&source.lines) {
                errors.push(PlanStructureError::UnclosedFence { line });
            }
            errors.extend(identity.error.map(PlanStructureError::Identity));
            errors.extend(outline.errors.into_iter().map(PlanStructureError::Outline));
            errors.extend(details.errors.into_iter().map(PlanStructureError::Detail));
            errors.extend(
                manifest
                    .errors
                    .into_iter()
                    .map(PlanStructureError::Manifest),
            );
            if !errors.is_empty() {
                return Err(structure_refusal(&path, &errors));
            }
            Ok(source.source_hash)
        })
        .await
    }

    async fn verify(&self) -> Result<(), Refusal> {
        let folder = Arc::clone(&self.folder);
        let path = self.path.clone();
        let bytes = Arc::clone(&self.bytes);
        blocking(move || Ok(folder.verify_source(&path, &bytes)?)).await
    }
}

fn structure_refusal(path: &Path, errors: &[PlanStructureError<'_>]) -> Refusal {
    let messages = gobby_plans::structure_errors::structural_errors(path, errors);
    Refusal::Invalid(
        messages
            .iter()
            .map(|message| {
                message
                    .strip_prefix("Plan file is not contract-conforming: ")
                    .unwrap_or(message)
            })
            .collect::<Vec<_>>()
            .join("; "),
    )
}

enum Effect {
    Coverage(PlanRecord, PlanInput),
    RemoveCoverage(PlanRecord, Arc<PlanFolder>),
    None,
}

struct PendingArchive {
    moved: ArchiveMove,
    _guard: Arc<PlanFolder>,
}

async fn write(
    pool: &Pool,
    verb: Verb,
    context: &ToolContext,
    args: &Value,
    max_plan_bytes: u64,
) -> Result<Value, Refusal> {
    let mut pending_archive = None;
    let result = pool
        .fenced_transaction(None, async |tx| {
            require_owned_machine(tx, context).await?;
            if matches!(verb, Verb::Create) {
                return create(tx, context, args, max_plan_bytes).await;
            }
            let project = resolve_project(tx, text(args, "project"), context).await?;
            let selector = text(args, "plan_id").unwrap_or_default();
            let record = registry::get_plan(tx, selector, project)
                .await?
                .ok_or_else(|| Refusal::Missing(selector.to_owned()))?;
            if matches!(verb, Verb::Archive) && record.state == "archived" {
                let folder =
                    guarded_folder(tx, context, record.project_id, None, max_plan_bytes).await?;
                lock_current(tx, &record).await?;
                let path = folder.relative(Path::new(&record.plan_path))?;
                let row = record.clone();
                blocking(move || {
                    if path.starts_with("completed") {
                        folder.finish_archive(&path)?;
                    }
                    if row.plan_kind == "implementation" {
                        remove_coverage(&folder, &row)?;
                    }
                    Ok(())
                })
                .await?;
                return Ok((json!({"ok": true, "plan": record.answer()}), Effect::None));
            }
            if matches!(verb, Verb::Delete) && record.plan_kind == "strategy" {
                lock_current(tx, &record).await?;
                let deleted = registry::delete(tx, record.id).await?;
                return Ok((json!({"ok": true, "deleted": deleted}), Effect::None));
            }
            let overlay = matches!(verb, Verb::Regenerate | Verb::UpdateHash)
                .then(|| text(args, "project"))
                .flatten();
            let folder =
                guarded_folder(tx, context, record.project_id, overlay, max_plan_bytes).await?;
            lock_current(tx, &record).await?;
            match verb {
                Verb::Archive => {
                    let input = PlanInput::load(Arc::clone(&folder), &record.plan_path).await?;
                    let destination = Path::new("completed").join(&input.path);
                    let stored = PlanFolder::stored_path(&destination);
                    let archive_path = stored.to_str().ok_or(FileError::Outside)?;
                    let updated = registry::archive(tx, &record, archive_path).await?;
                    let moved = blocking(move || {
                        Ok(input
                            .folder
                            .stage_archive(&input.path, &destination, &input.bytes)?)
                    })
                    .await?;
                    pending_archive = Some(PendingArchive {
                        moved,
                        _guard: Arc::clone(&folder),
                    });
                    Ok((
                        json!({"ok": true, "plan": updated.answer()}),
                        Effect::RemoveCoverage(record, folder),
                    ))
                }
                Verb::Delete => {
                    let deleted = registry::delete(tx, record.id).await?;
                    Ok((
                        json!({"ok": true, "deleted": deleted}),
                        Effect::RemoveCoverage(record, folder),
                    ))
                }
                Verb::UpdateHash => {
                    let input = PlanInput::load(folder, &record.plan_path).await?;
                    let hash = input.draft_hash(&record.plan_kind).await?;
                    input.verify().await?;
                    let (record, changed) = registry::set_hash(tx, record, &hash).await?;
                    let answer = json!({"ok": true, "plan": record.answer()});
                    let effect = if changed && record.plan_kind == "implementation" {
                        Effect::Coverage(record, input)
                    } else {
                        Effect::None
                    };
                    Ok((answer, effect))
                }
                Verb::Regenerate => {
                    let input = PlanInput::load(folder, &record.plan_path).await?;
                    let path = generate(tx, &record, input).await?;
                    Ok((json!({"ok": true, "manifest_path": path}), Effect::None))
                }
                _ => Err(Refusal::Worker),
            }
        })
        .await;
    let (answer, effect) = match result {
        Ok(done) => done,
        Err(error) => {
            // An unknown COMMIT outcome leaves both names readable. A retry uses the
            // committed row to decide which link to remove.
            if !matches!(
                error,
                Refusal::Database(
                    TransactionError::IndeterminateCommit(_)
                        | TransactionError::IndeterminateCommitTimeout
                )
            ) && let Some(archive) = pending_archive
            {
                blocking(move || Ok(archive.moved.rollback()?)).await?;
            }
            return Err(error);
        }
    };
    match effect {
        Effect::Coverage(record, input) => {
            // Commit the row first. A failed regeneration leaves prior YAML available and
            // the committed hash identifies the bytes for an explicit retry.
            pool.fenced_transaction(None, async |tx| {
                lock_current(tx, &record).await?;
                generate(tx, &record, input).await
            })
            .await?;
        }
        Effect::RemoveCoverage(record, folder) => {
            // The archive or deletion is already committed. Removing the original link
            // and its coverage is separately fenced.
            pool.fenced_transaction(None, async |tx| {
                let active: bool = tx
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM plans WHERE project_id = $1
                        AND plan_id = $2 AND state = 'active')",
                        &[&record.project_id, &record.plan_id],
                    )
                    .await?
                    .try_get(0)?;
                if active {
                    return Err(Refusal::Changed);
                }
                blocking(move || {
                    if let Some(archive) = pending_archive {
                        archive.moved.finish()?;
                    }
                    if record.plan_kind == "implementation" {
                        remove_coverage(&folder, &record)?;
                    }
                    Ok(())
                })
                .await
            })
            .await?;
        }
        Effect::None => {}
    }
    Ok(answer)
}

async fn create(
    tx: &Transaction<'_>,
    context: &ToolContext,
    args: &Value,
    max_plan_bytes: u64,
) -> Result<(Value, Effect), Refusal> {
    let path = text(args, "plan_path").unwrap_or_default();
    let inferred = Path::new(path)
        .file_stem()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("task-"))
        .and_then(|name| name.split('-').next())
        .filter(|seq| !seq.is_empty() && seq.bytes().all(|byte| byte.is_ascii_digit()));
    let Some(reference) = text(args, "root_task_ref")
        .filter(|root| !root.is_empty())
        .or(inferred)
    else {
        return Ok((
            json!({"ok": false, "error": "missing_root_task_ref"}),
            Effect::None,
        ));
    };
    let project = resolve_project(tx, text(args, "project"), context)
        .await?
        .ok_or(Refusal::ProjectRequired)?;
    let folder = guarded_folder(tx, context, project, None, max_plan_bytes).await?;
    let plan = PlanInput::load(folder, path).await?;
    let plan_kind = text(args, "plan_kind").unwrap_or("implementation");
    let hash = plan.draft_hash(plan_kind).await?;
    let reference = reference.trim();
    if reference.is_empty() {
        return Err(Refusal::BlankRef);
    }
    let found = resolve_task_reference_with(
        tx,
        |tx, sql, values| Box::pin(tx.query(sql, values)),
        reference,
        &project.to_string(),
    )
    .await?;
    if !matches!(found, ScopedRefResolution::Found(_)) {
        return Err(Refusal::Invalid(format!("Task not found: {reference}")));
    }
    let stored = PlanFolder::stored_path(&plan.path);
    plan.verify().await?;
    let record = registry::register(
        tx,
        Registration {
            project_id: project,
            plan_id: text(args, "plan_id").unwrap_or_default(),
            plan_path: stored.to_str().ok_or(FileError::Outside)?,
            plan_hash: &hash,
            plan_kind,
            root_task_ref: reference.strip_prefix('#').unwrap_or(reference),
            reactivate: args["reactivate"] == true,
        },
    )
    .await?;
    let answer = json!({"ok": true, "plan": record.answer()});
    let effect = if plan_kind == "implementation" {
        Effect::Coverage(record, plan)
    } else {
        Effect::None
    };
    Ok((answer, effect))
}

async fn lock_current(tx: &Transaction<'_>, record: &PlanRecord) -> Result<(), Refusal> {
    let found = tx
        .query_opt_as::<PlanRecord>(
            "SELECT * FROM plans WHERE id = $1 FOR UPDATE",
            &[&record.id],
        )
        .await?;
    if found.as_ref() != Some(record) {
        return Err(Refusal::Changed);
    }
    Ok(())
}

async fn generate(
    tx: &Transaction<'_>,
    record: &PlanRecord,
    input: PlanInput,
) -> Result<PathBuf, Refusal> {
    if record.plan_kind != "implementation" {
        return Err(Refusal::Invalid(format!(
            "{} plan '{}' does not carry a coverage manifest",
            record.plan_kind, record.plan_id
        )));
    }
    let tasks = coverage_tasks(tx, record.project_id).await?;
    let record = record.clone();
    blocking(move || {
        let path = input.folder.absolute(&input.path);
        let hash = decode_plan(&input.bytes)
            .map_err(|error| structure_refusal(&path, &[PlanStructureError::Decode(error)]))?
            .source_hash;
        let stored_hash = record.plan_hash.as_deref().unwrap_or_default();
        if hash != stored_hash {
            return Err(Refusal::Invalid(format!(
                "plan hash '{stored_hash}' does not match parsed hash '{hash}'"
            )));
        }
        let structure = validate_implementation_structure(&path, &input.bytes, None)
            .map_err(|errors| structure_refusal(&path, &errors))?;
        let payload = evaluate_coverage(&structure, &record, &tasks);
        Ok(publish_coverage(
            &input.folder,
            &input.path,
            &input.bytes,
            &record,
            payload,
            true,
        )?)
    })
    .await
}

async fn validate(
    pool: Arc<Pool>,
    context: ToolContext,
    plan_file: &str,
    max_plan_bytes: u64,
) -> Value {
    match validate_inner(pool, context, plan_file, max_plan_bytes).await {
        Ok(value) => value,
        Err(refusal) => json!({
            "valid": false, "errors": [refusal.message()], "warnings": [],
            "symbol_validation": {"status": "skipped", "checked_targets": [], "checked_symbols": [], "issues": []},
        }),
    }
}

async fn validate_inner(
    pool: Arc<Pool>,
    context: ToolContext,
    plan_file: &str,
    max_plan_bytes: u64,
) -> Result<Value, Refusal> {
    let machine = context
        .machine_id
        .as_deref()
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or(Refusal::MachineRequired)?;
    let project = context
        .project_id
        .as_deref()
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or(Refusal::ProjectRequired)?;
    let root = pool.read_snapshot(async |tx| {
        require_owned_machine(tx, &context).await?;
        let primary = checkout(tx, &context, project, None).await?;
        let session = context.session_id.as_deref();
        let workspace = tx.query_opt(
            "SELECT workspace_path FROM sessions WHERE id::text = $1 AND machine_id = $2 AND project_id = $3",
            &[&session, &machine, &project],
        ).await?.and_then(|row| row.get::<_, Option<String>>(0));
        let overlays = tx.query(
            "SELECT worktree_path FROM worktrees WHERE project_id = $1 AND machine_id = $2
             UNION ALL SELECT clone_path FROM clones WHERE project_id = $1 AND machine_id = $2",
            &[&project, &machine],
        ).await?.into_iter().map(|row| row.get::<_, String>(0)).collect::<Vec<_>>();
        let requested = PathBuf::from(plan_file);
        blocking(move || {
            let overlays = overlays.iter().map(Path::new).collect::<Vec<_>>();
            gobby_plans::checkout::select_plan_root(
                &requested, workspace.as_deref().map(Path::new), &overlays, Some(&primary)
            ).map_err(|error| Refusal::Invalid(error.to_string()))
        }).await
    }).await?;
    let plan_path = root.join(plan_file);
    let relative = PathBuf::from(plan_file);
    let runtime = tokio::runtime::Handle::current();
    blocking(move || {
        let folder =
            match PlanFolder::open_with_limit(root.clone(), &project.to_string(), max_plan_bytes) {
                Ok(folder) => folder,
                Err(FileError::Missing(_)) => {
                    return Ok(plan_answer(&plan_path, &PlanFileOutcome::NotFound));
                }
                Err(refusal) => return Err(refusal.into()),
            };
        let relative = match folder.relative(&relative) {
            Ok(relative) => relative,
            Err(_) => return Ok(plan_answer(&plan_path, &PlanFileOutcome::OutsideCheckout)),
        };
        let bytes = match folder.read(&relative) {
            Ok(bytes) => bytes,
            Err(error) => {
                let outcome = match error {
                    FileError::Missing(_) => PlanFileOutcome::NotFound,
                    FileError::Symlink => PlanFileOutcome::SymlinkedPath,
                    FileError::Limit => PlanFileOutcome::TooLarge,
                    _ => PlanFileOutcome::Unreadable,
                };
                return Ok(plan_answer(&plan_path, &outcome));
            }
        };
        let roots = folder
            .checkout_identity()
            .and_then(|identity| LandingRoots::verify(&root, identity));
        let ready = match runtime.block_on(validate_plan_through_completion(
            &pool, project, &plan_path, &bytes, None, roots,
        )) {
            PlanCompletionOutcome::Ready(ready) => ready,
            PlanCompletionOutcome::Structural(errors) => {
                return Ok(plan_answer(
                    &plan_path,
                    &PlanFileOutcome::Structural(&errors),
                ));
            }
            PlanCompletionOutcome::ExemptionsUnavailable(error) => {
                return Ok(plan_answer(
                    &plan_path,
                    &PlanFileOutcome::ExemptionsUnavailable(&error),
                ));
            }
        };
        let project_id = project.to_string();
        let context = ProjectContext {
            id: ContextValue::Text(project_id.clone()),
            project_path: ContextValue::Text(root.to_string_lossy().into_owned()),
            ..ProjectContext::default()
        };
        let index = HubSymbolIndex::from_pool(pool, runtime, machine);
        let validation = ready.validate(
            Some(&context),
            Some(&index),
            &PlanValidationOptions {
                expected_project_id: Some(&project_id),
                require_symbol_validation: true,
                consumer_coverage_blocking: false,
            },
        );
        Ok(plan_answer(
            &plan_path,
            &PlanFileOutcome::Validated(&ready.structure, &validation),
        ))
    })
    .await
}
