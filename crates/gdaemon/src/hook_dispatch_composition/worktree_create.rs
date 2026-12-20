use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use gobby_core::{
    git_child::{GitExit, run_git},
    hook_ledger::EpochScope,
    postgres_pool::Pool,
    route_family::BoxFut,
};
use gobby_ingress::{
    project_checkouts::{CheckoutRow, checkouts_for_machine},
    seams::{HandlerError, HookHandlers},
};
use gobby_workflows::{
    engine::driver::PassProject,
    event::{HookDecision, HookEvent, HookEventType, HookResponse},
};
use uuid::Uuid;

pub(super) struct WorktreeCreateHandlers<'a> {
    pub(super) inner: &'a dyn HookHandlers,
    pub(super) scope: EpochScope,
    pub(super) project: PassProject,
    pub(super) hub_machine: Uuid,
    pub(super) pool: &'a Pool,
    pub(super) deadline: Instant,
}

impl WorktreeCreateHandlers<'_> {
    fn owns(&self, event_type: HookEventType) -> bool {
        event_type == HookEventType::WorktreeCreate
            && self.scope == EpochScope::Local
            && matches!(self.project, PassProject::Project(_))
    }

    async fn detached_head(&self, cwd: &Path, project: Uuid) -> bool {
        let deadline = self.deadline;
        let Ok(Ok(rows)) = tokio::time::timeout_at(
            deadline.into(),
            checkouts_for_machine(self.pool, self.hub_machine),
        )
        .await
        else {
            return false;
        };
        let cwd = cwd.to_path_buf();
        let probe = tokio::task::spawn_blocking(move || {
            let Some(root) = registered_checkout(&cwd, rows, project) else {
                return false;
            };
            let timeout = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(5));
            if timeout.is_zero() {
                return false;
            }
            let args = ["--git-dir=.git", "symbolic-ref", "--quiet", "HEAD"].map(OsString::from);
            run_git(&root, &args, None, timeout)
                .is_ok_and(|result| result.status == GitExit::Code(1))
        });
        matches!(
            tokio::time::timeout_at(deadline.into(), probe).await,
            Ok(Ok(true))
        )
    }
}

impl HookHandlers for WorktreeCreateHandlers<'_> {
    fn has_handler(&self, event_type: HookEventType) -> bool {
        self.owns(event_type) || self.inner.has_handler(event_type)
    }

    fn handle_session_start<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        self.inner.handle_session_start(event)
    }

    fn handle_session_end<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        self.inner.handle_session_end(event)
    }

    fn handle_event<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        Box::pin(async move {
            if self.owns(event.event_type)
                && let PassProject::Project(project) = self.project
                && let Some(name) = event.data.get("name").and_then(serde_json::Value::as_str)
                && !name.trim().is_empty()
                && let Some(path) = event.cwd.as_deref().map(Path::new)
                && path.is_absolute()
                && self.detached_head(path, project).await
            {
                return Ok(HookResponse {
                    decision: HookDecision::Block,
                    reason: Some(format!(
                        "Cannot create branch '{name}': Detached HEAD requires an explicit base branch; retry with base_branch."
                    )),
                    ..HookResponse::default()
                });
            }
            if self.owns(event.event_type) && !self.inner.has_handler(event.event_type) {
                return Ok(HookResponse::default());
            }
            self.inner.handle_event(event).await
        })
    }
}

/// The root of `project`'s registered checkout that holds `cwd`; `None` when a deeper or equal
/// root belongs to another project.
pub(crate) fn registered_checkout(
    cwd: &Path,
    rows: Vec<CheckoutRow>,
    project: Uuid,
) -> Option<PathBuf> {
    let cwd = cwd.canonicalize().ok()?;
    let mut roots = rows
        .into_iter()
        .filter_map(|row| {
            let root = Path::new(&row.root_path);
            if !root.is_absolute() {
                return None;
            }
            let root = root.canonicalize().ok()?;
            (root.parent().is_some() && cwd.starts_with(&root)).then_some((
                root.components().count(),
                row.project_id.parse::<Uuid>().ok(),
                root,
            ))
        })
        .collect::<Vec<_>>();
    roots.sort_unstable_by_key(|(depth, _, _)| *depth);
    let (depth, owner, root) = roots.pop()?;
    if owner != Some(project)
        || roots
            .iter()
            .rev()
            .take_while(|(len, _, _)| *len == depth)
            .any(|(_, owner, other)| *owner != Some(project) || *other != root)
    {
        return None;
    }
    Some(root)
}
