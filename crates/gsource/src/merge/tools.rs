use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use uuid::Uuid;

use super::operation::{self, Error, Owner, Result};
use super::{landscape, lifecycle, resolution};

/// The model receives only the current conflict hunks. Storage and Git remain in this family.
pub trait MergeResolver: Send + Sync {
    fn resolve(&self, prompt: String) -> BoxFut<'_, Option<String>>;
}

#[derive(Clone)]
pub struct MergeFamily {
    pool: Arc<Pool>,
    machine: Option<Uuid>,
    resolver: Arc<OnceLock<Arc<dyn MergeResolver>>>,
}

impl MergeFamily {
    pub fn new(
        pool: Arc<Pool>,
        machine: Option<Uuid>,
        resolver: Option<Arc<dyn MergeResolver>>,
    ) -> Self {
        Self::with_resolver_slot(
            pool,
            machine,
            Arc::new(resolver.map(OnceLock::from).unwrap_or_default()),
        )
    }

    /// Read the selected resolver from a slot that daemon startup may fill after composition.
    pub fn with_resolver_slot(
        pool: Arc<Pool>,
        machine: Option<Uuid>,
        resolver: Arc<OnceLock<Arc<dyn MergeResolver>>>,
    ) -> Self {
        Self {
            pool,
            machine,
            resolver,
        }
    }

    fn owner(&self, context: &ToolContext) -> Result<Owner> {
        let (session, project, user) = match context.caller.as_ref() {
            Some(ToolCaller::Session {
                session_id,
                project_id,
                user_id: Some(user),
            })
            | Some(ToolCaller::Agent {
                session_id,
                project_id,
                user_id: Some(user),
                ..
            }) => (session_id, project_id, user),
            _ => return Err(Error::Denied),
        };
        if context.session_id.as_ref() != Some(session)
            || context.project_id.as_ref() != Some(project)
        {
            return Err(Error::Denied);
        }
        let machine = self.machine.ok_or(Error::Denied)?;
        if context
            .caller_machine
            .as_deref()
            .and_then(|s| Uuid::parse_str(s).ok())
            != Some(machine)
        {
            return Err(Error::Denied);
        }
        Ok(Owner {
            session: Uuid::parse_str(session).map_err(|_| Error::Denied)?,
            project: Uuid::parse_str(project).map_err(|_| Error::Denied)?,
            user: Uuid::parse_str(user).map_err(|_| Error::Denied)?,
            machine,
        })
    }

    async fn registered(
        &self,
        owner: &Owner,
        tool: &str,
        args: &Value,
    ) -> Result<Option<(Uuid, PathBuf, String)>> {
        let client = self.pool.get().await.map_err(|_| Error::Store)?;
        let row = client.query_opt(
            "SELECT s.id FROM sessions s JOIN machines m ON m.id=s.machine_id
             WHERE s.id=$1 AND s.project_id=$2 AND s.machine_id=$3 AND s.status='active' AND m.owner_user_id=$4",
            &[&owner.session,&owner.project,&owner.machine,&owner.user],
        ).await.map_err(|_| Error::Store)?;
        if row.is_none() {
            return Err(Error::Denied);
        }
        if tool == "analyze_merge_landscape" || tool == "predict_conflicts" {
            return Ok(None);
        }
        let (predicate, key) = match tool {
            "merge_status" | "merge_apply" | "merge_abort" => (
                "w.id IN (SELECT worktree_id FROM merge_resolutions WHERE id::text=$3)",
                "resolution_id",
            ),
            "merge_resolve" => (
                "w.id IN (SELECT r.worktree_id FROM merge_resolutions r JOIN merge_conflicts c ON c.resolution_id=r.id WHERE c.id::text=$3)",
                "conflict_id",
            ),
            "probe_branch_protection"
                if args["repo_path"].as_str().is_some_and(|s| !s.is_empty()) =>
            {
                ("w.worktree_path=$3", "repo_path")
            }
            "merge_start" => ("w.id::text=$3", "worktree_id"),
            _ => ("starts_with(w.id::text,$3) AND $3<>''", "worktree_id"),
        };
        let value = args[key].as_str().unwrap_or_default();
        let sql = format!("SELECT w.id,w.worktree_path,coalesce(w.base_branch,'main') FROM worktrees w
            WHERE w.project_id=$1 AND w.machine_id=$2 AND {predicate} AND w.status='active' ORDER BY w.id LIMIT 2");
        let rows = client
            .query(&sql, &[&owner.project, &owner.machine, &value])
            .await
            .map_err(|_| Error::Store)?;
        if rows.len() > 1 {
            if key == "worktree_id" {
                let ids = rows
                    .iter()
                    .map(|row| row.get::<_, Uuid>(0).to_string())
                    .collect::<Vec<_>>();
                return Err(Error::Ambiguous(value.into(), ids));
            }
            return Err(Error::Denied);
        }
        Ok(rows.first().map(|row| {
            (
                row.get(0),
                PathBuf::from(row.get::<_, String>(1)),
                row.get(2),
            )
        }))
    }

    async fn dispatch(&self, tool: &str, context: &ToolContext, args: &Value) -> Result<Value> {
        let owner = self.owner(context)?;
        if let Some(error) = validate(tool, args) {
            return Ok(error);
        }
        let registered = match self.registered(&owner, tool, args).await {
            Err(Error::Ambiguous(key, ids)) => {
                return Ok(lookup_failure(
                    tool,
                    format!(
                        "Ambiguous worktree reference '{key}' matches: {}. Pass the full worktree UUID to disambiguate.",
                        ids.join(", ")
                    ),
                ));
            }
            result => result?,
        };
        if tool == "analyze_merge_landscape" || tool == "predict_conflicts" {
            return landscape::survey(&self.pool, &owner, tool, args).await;
        }
        let Some((worktree, root, base)) = registered else {
            let error = match tool {
                "merge_start" => format!(
                    "Worktree '{}' not found or has no path",
                    text(args, "worktree_id")
                ),
                "merge_status" | "merge_apply" | "merge_abort" => {
                    format!("Resolution '{}' not found", text(args, "resolution_id"))
                }
                "merge_resolve" => format!("Conflict '{}' not found", text(args, "conflict_id")),
                "probe_branch_protection" => {
                    "repo_path or resolvable worktree_id is required".into()
                }
                _ => format!("Worktree '{}' not found", text(args, "worktree_id")),
            };
            return Ok(lookup_failure(tool, error));
        };
        if root.as_os_str().is_empty() {
            let message = if tool == "merge_start" {
                "not found or has no path"
            } else {
                "has no path on disk"
            };
            return Ok(lookup_failure(
                tool,
                format!("Worktree '{}' {message}", text(args, "worktree_id")),
            ));
        }
        let id = text(args, "resolution_id");
        let value = match tool {
            "merge_start" => {
                operation::start(
                    &self.pool,
                    &root,
                    owner.project,
                    worktree,
                    text(args, "source_branch"),
                    args["target_branch"]
                        .as_str()
                        .filter(|v| !v.is_empty())
                        .unwrap_or(&base),
                    args["strategy"].as_str().unwrap_or("auto"),
                    Some(&owner),
                    self.resolver.get().map(Arc::as_ref),
                )
                .await
            }
            "merge_status" => {
                lifecycle::status(
                    &self.pool,
                    &root,
                    id,
                    args["include_content"] == true,
                    Some(&owner),
                )
                .await
            }
            "merge_abort" => operation::abort(&self.pool, &root, id, Some(&owner)).await,
            "merge_resolve" => {
                resolution::resolve(
                    &self.pool,
                    &root,
                    &owner,
                    args,
                    self.resolver.get().map(Arc::as_ref),
                )
                .await?
            }
            "merge_apply" => resolution::apply(&self.pool, &root, &owner, id).await?,
            _ => landscape::run(&self.pool, &root, &owner, worktree, tool, args).await?,
        };
        Ok(value)
    }

    fn tool(
        &self,
        name: &'static str,
        description: &'static str,
        read_only: bool,
        properties: Value,
        required: &[&str],
    ) -> ToolDefinition {
        let family = self.clone();
        let schema = json!({"type":"object","properties":properties,"required":required,"additionalProperties":false});
        ToolDefinition::from_input_schema(name, description, schema, move |context, args| {
            let family = family.clone();
            async move {
                let value = family
                    .dispatch(name, &context, &args)
                    .await
                    .unwrap_or_else(|e| e.reply("Merge operation unavailable"));
                // Git has already started this merge. Keep the structured recovery reply.
                let started_recovery = name == "merge_start"
                    && value["resolution_id"].is_string()
                    && value["next_step"] == "merge_status";
                if let Some(code) = value["error_code"].as_str()
                    && !started_recovery
                {
                    return Err(ToolError::Failed {
                        code: code.into(),
                        message: text(&value, "error").into(),
                    });
                }
                Ok(value)
            }
        })
        .read_only(read_only)
    }
}

pub(super) fn text<'a>(args: &'a Value, key: &str) -> &'a str {
    args[key].as_str().unwrap_or_default()
}

fn lookup_failure(tool: &str, error: String) -> Value {
    let mut response = json!({"success":false,"error":error});
    if tool == "verify_in_worktree" {
        response["failure_category"] = json!("environment");
    }
    response
}

fn validate(tool: &str, args: &Value) -> Option<Value> {
    let missing = match tool {
        "merge_start" if text(args, "worktree_id").is_empty() => "worktree_id is required",
        "merge_start" | "merge_subset" if text(args, "source_branch").is_empty() => {
            "source_branch is required"
        }
        "merge_status" | "merge_apply" | "merge_abort"
            if text(args, "resolution_id").is_empty() =>
        {
            "resolution_id is required"
        }
        "merge_status" if Uuid::parse_str(text(args, "resolution_id")).is_err() => {
            "Invalid resolution ID"
        }
        "merge_resolve" if text(args, "conflict_id").is_empty() => "conflict_id is required",
        "predict_conflicts" if args["worktree_ids"].as_array().is_none_or(Vec::is_empty) => {
            "worktree_ids must be non-empty"
        }
        "cherry_pick_into_worktree" if args["commits"].as_array().is_none_or(Vec::is_empty) => {
            "commits must be non-empty"
        }
        "merge_subset" if args["paths"].as_array().is_none_or(Vec::is_empty) => {
            "paths must be non-empty"
        }
        "verify_in_worktree" if text(args, "command").trim().is_empty() => {
            return Some(
                json!({"success":false,"error":"command is required","failure_category":"code"}),
            );
        }
        _ => return None,
    };
    Some(json!({"success":false,"error":missing}))
}

impl ToolFamily for MergeFamily {
    fn server(&self) -> ToolServer {
        let string = json!({"type":"string"});
        let optional = json!({"anyOf":[{"type":"string"},{"type":"null"}],"default":null});
        let strings = json!({"type":"array","items":{"type":"string"}});
        let resolution = json!({"resolution_id":string});
        let tools = vec![
            self.tool("merge_start","Start a merge. When configured, AI can prepare conflict resolutions for merge_apply. Conflicts without a resolution remain available to merge_resolve.",false,
                json!({"worktree_id":string,"source_branch":string,"target_branch":optional,"strategy":{"type":"string","default":"auto"}}), &["worktree_id","source_branch"]),
            self.tool("merge_status","Get the status of a merge resolution. Conflict file contents are omitted by default; pass include_content=true only when full content is needed.",false,
                json!({"resolution_id":string,"include_content":{"type":"boolean","default":false}}), &["resolution_id"]),
            self.tool("merge_resolve","Store a manual resolution or ask AI to resolve the conflicted hunks, with whole-file fallback. Use merge_apply to write the stored content.",false,
                json!({"conflict_id":string,"resolved_content":optional,"use_ai":{"type":"boolean","default":true}}), &["conflict_id"]),
            self.tool("merge_apply","Apply all resolved conflicts and complete the merge.",false,resolution.clone(),&["resolution_id"]),
            self.tool("merge_abort","Abort the merge operation and restore the previous state.",false,resolution,&["resolution_id"]),
            self.tool("probe_branch_protection","Probe whether a target branch rejects a direct push via git dry-run.",true,
                json!({"repo_path":optional,"branch":optional,"worktree_id":optional}),&[]),
            self.tool("analyze_merge_landscape","List unmerged worktrees with branch, base, divergence stats, files touched, last commit time, and the originating task ref. Used to survey a merge campaign before planning.",true,
                json!({"project_id":optional}),&[]),
            self.tool("predict_conflicts","Run `git merge-tree` simulations between worktree branches to predict which pairs will conflict. Returns conflict file lists per pair, plus predicted conflicts when each branch is merged into the target. If target_branch is omitted, each worktree uses its stored base_branch. No side effects.",true,
                json!({"worktree_ids":strings,"target_branch":optional}),&["worktree_ids"]),
            self.tool("cherry_pick_into_worktree","Cherry-pick one or more commits into a worktree. On conflict, returns the conflicted file list and leaves CHERRY_PICK_HEAD in place so the caller can route to the resolve flow or call inspect_merge_state.",false,
                json!({"worktree_id":string,"commits":strings}),&["worktree_id","commits"]),
            self.tool("merge_subset","Pull a subset of paths from another branch into the worktree using `git checkout source -- <paths>`, stage them, and commit. Use when a full merge would pull in unwanted changes.",false,
                json!({"worktree_id":string,"source_branch":string,"paths":strings,"commit_message":optional}),&["worktree_id","source_branch","paths"]),
            self.tool("verify_in_worktree","Run a built-in read-only Git probe or exact argv declared by the registered project for verification. Run from the worktree and return the exit code, stdout, and stderr.",false,
                json!({"worktree_id":string,"command":string,"timeout":{"type":"integer","default":300},"final":{"type":"boolean","default":false}}),&["worktree_id","command"]),
            self.tool("inspect_merge_state","Detect whether a worktree is mid-merge, mid-cherry-pick, or mid-rebase, and list any unresolved files. Use to recover orphaned state before scheduling new merge work.",true,
                json!({"worktree_id":string}),&["worktree_id"]),
        ];
        ToolServer::new(
            "gobby-merge",
            "AI-powered merge conflict resolution - start merges, resolve conflicts, and apply resolutions",
            tools,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gobby_core::postgres_pool::PoolSettings;

    use super::*;

    #[tokio::test]
    async fn only_the_token_machine_makes_an_owner() {
        // No row reads the store, so the pool never connects.
        let pool = Pool::build(
            "postgresql://fixture@127.0.0.1:1/fixture",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-merge-owner".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("an unconnected pool");
        let machine = Uuid::new_v4();
        let family = MergeFamily::new(Arc::new(pool), Some(machine), None);
        let [session, project, user] = [(); 3].map(|()| Uuid::new_v4().to_string());
        let context = |token: Option<Uuid>| ToolContext {
            session_id: Some(session.clone()),
            project_id: Some(project.clone()),
            caller: Some(ToolCaller::Session {
                session_id: session.clone(),
                project_id: project.clone(),
                user_id: Some(user.clone()),
            }),
            caller_machine: token.map(|id| id.to_string()),
            // The daemon's own machine, which must never stand in for the token's.
            machine_id: Some(machine.to_string()),
            ..ToolContext::default()
        };
        assert!(family.owner(&context(Some(machine))).is_ok());
        for token in [None, Some(Uuid::new_v4())] {
            let refused = family.owner(&context(token));
            assert!(matches!(refused, Err(Error::Denied)), "{token:?}");
        }
    }
}
