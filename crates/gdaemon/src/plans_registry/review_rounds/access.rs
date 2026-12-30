//! Resolve admitted review participants and machine-registered plan paths.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_core::mcp::{ToolCaller, ToolContext};
use gobby_core::postgres_pool::Transaction;
use gobby_plans::guarded_files::{FileError, PlanFolder};
use gobby_plans::review::EvidenceError;
use gobby_plans::review::store::ReviewEvidence;
use serde_json::Value;
use uuid::Uuid;

use crate::plans_registry::service;

pub(super) const LIVE: &[&str] = &[
    "active",
    "paused",
    "waiting",
    "idle",
    "interrupted",
    "awaiting_input",
    "awaiting_approval",
    "awaiting_handoff",
];

pub(super) struct Caller {
    pub session: Uuid,
    pub project: Uuid,
    pub machine: Uuid,
    max_plan_bytes: u64,
}

impl Caller {
    pub(super) async fn admit(
        tx: &Transaction<'_>,
        request: &super::ReviewRequest<'_>,
    ) -> Result<Self, EvidenceError> {
        Self::admit_inner(tx, request, false).await
    }

    pub(super) async fn admit_for_publication(
        tx: &Transaction<'_>,
        request: &super::ReviewRequest<'_>,
    ) -> Result<Self, EvidenceError> {
        Self::admit_inner(tx, request, true).await
    }

    async fn admit_inner(
        tx: &Transaction<'_>,
        request: &super::ReviewRequest<'_>,
        publishing: bool,
    ) -> Result<Self, EvidenceError> {
        let context = request.context;
        let unauthorized =
            || EvidenceError::refusal("unauthorized_seat", "live project session required");
        let (session, project, user) = match &context.caller {
            Some(
                ToolCaller::Session {
                    session_id,
                    project_id,
                    user_id: Some(user),
                }
                | ToolCaller::Agent {
                    session_id,
                    project_id,
                    user_id: Some(user),
                    ..
                },
            ) => (session_id, project_id, user),
            _ => return Err(unauthorized()),
        };
        let session = Uuid::parse_str(session).map_err(|_| unauthorized())?;
        let project = Uuid::parse_str(project).map_err(|_| unauthorized())?;
        let user = Uuid::parse_str(user).map_err(|_| unauthorized())?;
        let machine = context
            .machine_id
            .as_deref()
            .ok_or_else(unauthorized)
            .and_then(|id| Uuid::parse_str(id).map_err(|_| unauthorized()))?;
        let query =
            "SELECT sessions.id FROM sessions JOIN machines ON machines.id = sessions.machine_id
             WHERE sessions.id = $1 AND sessions.project_id = $2 AND sessions.machine_id = $3
               AND machines.owner_user_id = $4 AND sessions.status = ANY($5)";
        let locked;
        let query = if publishing {
            locked = format!("{query} FOR SHARE OF sessions, machines");
            locked.as_str()
        } else {
            query
        };
        let admitted = tx
            .query_opt(query, &[&session, &project, &machine, &user, &LIVE])
            .await?;
        if admitted.is_none() {
            return Err(unauthorized());
        }
        Ok(Self {
            session,
            project,
            machine,
            max_plan_bytes: request.max_plan_bytes,
        })
    }
}

pub(super) async fn require_project(
    tx: &Transaction<'_>,
    context: &ToolContext,
    caller: &Caller,
    args: &Value,
) -> Result<(), EvidenceError> {
    if let Some(selector) = args["project"].as_str()
        && !matches!(service::resolve_project(tx, Some(selector), context).await, Ok(Some(id)) if id == caller.project)
    {
        return Err(EvidenceError::refusal(
            "project_not_found",
            "review project was not found",
        ));
    }
    Ok(())
}

pub(super) fn invalid_path() -> EvidenceError {
    EvidenceError::refusal(
        "invalid_plan_path",
        "plan path is unavailable in the registered checkout",
    )
}

pub(super) fn file_error(error: FileError) -> EvidenceError {
    match error {
        FileError::Symlink => {
            EvidenceError::refusal("invalid_plan_path", "Plan file path contains a symlink")
        }
        FileError::Metadata(_) => EvidenceError::refusal(
            "invalid_plan_path",
            "project metadata recovery or validation prevents plan access",
        ),
        _ => invalid_path(),
    }
}

pub(super) async fn block<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, EvidenceError> + Send + 'static,
) -> Result<T, EvidenceError> {
    tokio::task::spawn_blocking(work).await.map_err(|_| {
        EvidenceError::refusal(
            "review_evidence_failed",
            "plan review operation could not finish",
        )
    })?
}

pub(super) struct ReviewFile {
    pub folder: Arc<PlanFolder>,
    pub relative: PathBuf,
    pub bytes: Vec<u8>,
}

impl ReviewFile {
    pub(super) async fn open(
        tx: &Transaction<'_>,
        context: &ToolContext,
        caller: &Caller,
        path: &Path,
    ) -> Result<Self, EvidenceError> {
        let (folder, relative) = Self::locate(tx, context, caller, path).await?;
        Self::read(folder, relative).await
    }

    async fn locate(
        tx: &Transaction<'_>,
        context: &ToolContext,
        caller: &Caller,
        path: &Path,
    ) -> Result<(Arc<PlanFolder>, PathBuf), EvidenceError> {
        let primary = service::checkout(tx, context, caller.project, None).await;
        let workspace = tx
            .query_one(
                "SELECT workspace_path FROM sessions WHERE id = $1",
                &[&caller.session],
            )
            .await?
            .try_get::<_, Option<String>>(0)?;
        let overlays = tx
            .query(
                "SELECT worktree_path FROM worktrees WHERE machine_id = $1 AND project_id = $2
             UNION SELECT clone_path FROM clones WHERE machine_id = $1 AND project_id = $2",
                &[&caller.machine, &caller.project],
            )
            .await?
            .into_iter()
            .map(|row| row.try_get::<_, String>(0))
            .collect::<Result<Vec<_>, _>>()?;
        let path = path.to_path_buf();
        let project = caller.project.to_string();
        let max_plan_bytes = caller.max_plan_bytes;
        block(move || {
            let overlays = overlays.iter().map(Path::new).collect::<Vec<_>>();
            let root = gobby_plans::checkout::select_plan_root(
                &path,
                workspace.as_deref().map(Path::new),
                &overlays,
                primary.as_ref().ok().map(PathBuf::as_path),
            )
            .map_err(|_| invalid_path())?;
            let folder = Arc::new(
                PlanFolder::open_with_limit(root, &project, max_plan_bytes).map_err(file_error)?,
            );
            let relative = folder.relative(&path).map_err(file_error)?;
            Ok((folder, relative))
        })
        .await
    }

    async fn read(folder: Arc<PlanFolder>, relative: PathBuf) -> Result<Self, EvidenceError> {
        block(move || {
            let bytes = folder.read(&relative).map_err(file_error)?;
            Ok(Self {
                folder,
                relative,
                bytes,
            })
        })
        .await
    }

    pub(super) async fn for_evidence(
        tx: &Transaction<'_>,
        context: &ToolContext,
        caller: &Caller,
        record: &ReviewEvidence,
        requested: Option<&str>,
    ) -> Result<Self, EvidenceError> {
        let (folder, relative) =
            Self::evidence_location(tx, context, caller, record, requested).await?;
        Self::read(folder, relative).await
    }

    pub(super) async fn evidence_location(
        tx: &Transaction<'_>,
        context: &ToolContext,
        caller: &Caller,
        record: &ReviewEvidence,
        requested: Option<&str>,
    ) -> Result<(Arc<PlanFolder>, PathBuf), EvidenceError> {
        let source = record.source_plan_path.as_deref();
        let path = requested
            .filter(|path| Path::new(path).is_absolute())
            .or(source)
            .or(requested)
            .unwrap_or(&record.plan_path);
        let (folder, relative) = Self::locate(tx, context, caller, Path::new(path)).await?;
        let stored = PlanFolder::stored_path(&relative);
        if stored != Path::new(&record.plan_path)
            || source.is_some_and(|path| folder.absolute(&relative) != Path::new(path))
            || requested.is_some_and(|path| {
                !Path::new(path).is_absolute()
                    && folder.relative(Path::new(path)).ok().as_ref() != Some(&relative)
            })
        {
            return Err(invalid_path());
        }
        Ok((folder, relative))
    }

    pub(super) fn absolute(&self) -> PathBuf {
        self.folder.absolute(&self.relative)
    }

    pub(super) async fn verify(self) -> Result<Self, EvidenceError> {
        block(move || {
            self.folder
                .verify_source(&self.relative, &self.bytes)
                .map_err(file_error)?;
            Ok(self)
        })
        .await
    }
}
