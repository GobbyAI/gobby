use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{SystemTime, UNIX_EPOCH};

use gobby_agents::spawn_evaluation::{DiagnosticLevel, SpawnDiagnostic};
use gobby_core::mcp::ToolContext;
use gobby_core::postgres_pool::{Pool, RowError, TransactionError};
use regex::Regex;
use serde_json::json;
use uuid::Uuid;

use crate::agent_spawn_facts::ParentFacts;

pub(super) struct Project {
    pub(super) id: Option<Uuid>,
    machine: Option<Uuid>,
    root: Option<PathBuf>,
}

pub(super) async fn read_project(
    pool: &Pool,
    ctx: &ToolContext,
    parent: Option<&ParentFacts>,
    explicit_path: Option<&str>,
) -> Result<Project, TransactionError> {
    let explicit_project = match explicit_path {
        Some(path) => {
            let path = if let Some(relative) = path.strip_prefix("~/") {
                dirs::home_dir().map_or_else(|| PathBuf::from(path), |home| home.join(relative))
            } else {
                PathBuf::from(path)
            };
            tokio::task::spawn_blocking(move || {
                let path = path.canonicalize().ok()?;
                let root = gobby_core::project::find_project_root(&path)?;
                gobby_core::project::read_project_id(&root)
                    .ok()?
                    .parse()
                    .ok()
            })
            .await
            .ok()
            .flatten()
        }
        None => None,
    };
    // A named path is authoritative: without metadata only the parent's project stands in.
    let id = explicit_project
        .or_else(|| parent.and_then(|facts| facts.project_id))
        .or_else(|| {
            explicit_path
                .is_none()
                .then(|| super::context_project(ctx))
                .flatten()
        });
    let caller_machine = ctx.machine_id.as_deref().and_then(|id| id.parse().ok());
    let parent_machine = parent.map(|facts| facts.machine_id);
    let machine = match (explicit_project, caller_machine, parent_machine) {
        // A foreign parent still scopes the definition, but its checkout is not local.
        (None, Some(caller), Some(parent)) if caller != parent => None,
        _ => caller_machine.or(parent_machine),
    };
    let root = match (id, machine) {
        (Some(id), Some(machine)) => {
            let row = pool
                .get()
                .await?
                .query_opt(
                    "SELECT root_path FROM project_checkouts
                     WHERE project_id = $1 AND machine_id = $2",
                    &[&id, &machine],
                )
                .await
                .map_err(RowError::from)?;
            row.map(|row| row.try_get::<_, String>(0).map(PathBuf::from))
                .transpose()
                .map_err(RowError::from)?
        }
        _ => None,
    };
    Ok(Project { id, machine, root })
}

pub(super) enum Isolation {
    Unneeded,
    Unavailable {
        project: Option<Uuid>,
        reason: String,
        warning: &'static str,
    },
    Branch {
        name: String,
        existing: Option<Uuid>,
        reuse: Option<String>,
    },
}

pub(super) fn read_isolation(
    pool: Arc<Pool>,
    project: Project,
    mode: &str,
    branch: Option<&str>,
) -> impl Future<Output = Result<Isolation, TransactionError>> + Send + use<> {
    let kind = match mode {
        "worktree" => Some((
            "worktree",
            "SELECT id FROM worktrees WHERE project_id = $1 AND machine_id = $2 AND branch_name = $3",
            "Worktree isolation requires dependencies",
        )),
        "clone" => Some((
            "clone",
            "SELECT id FROM clones WHERE project_id = $1 AND machine_id = $2 AND branch_name = $3 AND status <> 'cleanup'",
            "Clone isolation requires dependencies",
        )),
        _ => None,
    };
    let branch = kind.and(branch).map(sanitize_branch);
    async move {
        let Some((mode, query, warning)) = kind else {
            return Ok(Isolation::Unneeded);
        };
        // Inspect the held checkout identity before using its recorded isolation facts.
        let git_available = if let Some(root) = project.root {
            tokio::task::spawn_blocking(move || git_checkout_exists(&root))
                .await
                .unwrap_or(false)
        } else {
            false
        };
        if !git_available {
            let reason = project.id.map_or_else(
                || "Could not resolve target project for isolation".into(),
                |id| format!("No Git manager available for project '{id}'"),
            );
            return Ok(Isolation::Unavailable {
                project: project.id,
                reason,
                warning,
            });
        }
        // Python's preview supplies neither a task title nor a task sequence to branch naming.
        let name = branch
            .filter(|name| !name.is_empty())
            .unwrap_or_else(default_branch);
        let row = pool
            .get()
            .await?
            .query_opt(query, &[&project.id, &project.machine, &name])
            .await
            .map_err(RowError::from)?;
        let existing = row
            .map(|row| row.try_get(0))
            .transpose()
            .map_err(RowError::from)?;
        let reuse =
            existing.map(|_| format!("Existing {mode} found for branch '{name}' — will be reused"));
        Ok(Isolation::Branch {
            name,
            existing,
            reuse,
        })
    }
}

fn git_checkout_exists(root: &Path) -> bool {
    #[cfg(unix)]
    {
        gobby_core::git_checkout::CheckoutIdentity::at_path(root).is_ok()
    }
    #[cfg(not(unix))]
    {
        root.join(".git").exists()
    }
}

fn sanitize_branch(branch: &str) -> String {
    static INVALID: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"[\x00-\x1f\x7f ~^:?*\[\\{}]+").expect("literal invalid Git ref pattern")
    });
    let branch = gobby_runtime::pystr::strip(branch).replace("@{", "-");
    let branch = INVALID.replace_all(&branch, "-").replace("..", "-");
    let branch = branch
        .split('/')
        .map(|part| part.trim_start_matches('.'))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("/");
    let mut branch = branch.trim_matches(['.', '/', '-']);
    while let Some(prefix) = branch.strip_suffix(".lock") {
        branch = prefix.trim_end_matches(['.', '/', '-']);
    }
    branch.to_owned()
}

fn default_branch() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let suffix = Uuid::new_v4().simple().to_string();
    format!("agent/{seconds}-{}", &suffix[..8])
}

impl Isolation {
    pub(super) fn branch(&self) -> Option<&str> {
        match self {
            Self::Branch { name, .. } => Some(name),
            _ => None,
        }
    }

    pub(super) fn diagnostics(&self, mode: &str) -> Vec<SpawnDiagnostic<'_>> {
        match self {
            Self::Unavailable {
                project,
                reason,
                warning,
            } => vec![
                diagnostic(
                    DiagnosticLevel::Error,
                    if project.is_some() {
                        "GIT_MANAGER_UNAVAILABLE"
                    } else {
                        "PROJECT_CONTEXT_MISSING"
                    },
                    reason,
                ),
                diagnostic(DiagnosticLevel::Warning, "ISOLATION_DEPS_MISSING", warning),
            ],
            Self::Branch {
                name,
                existing: Some(id),
                reuse: Some(message),
            } => {
                let (code, key) = if mode == "worktree" {
                    ("EXISTING_WORKTREE", "worktree_id")
                } else {
                    ("EXISTING_CLONE", "clone_id")
                };
                let mut entry = diagnostic(DiagnosticLevel::Info, code, message);
                entry.detail.insert("branch".into(), json!(name));
                entry.detail.insert(key.into(), json!(id));
                vec![entry]
            }
            _ => Vec::new(),
        }
    }
}

fn diagnostic<'a>(
    level: DiagnosticLevel,
    code: &'static str,
    message: &'a str,
) -> SpawnDiagnostic<'a> {
    SpawnDiagnostic {
        layer: "checkout_mode",
        level,
        code,
        message,
        detail: Default::default(),
    }
}
