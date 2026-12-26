use std::{path::Path, time::Duration};

use gobby_core::git_child::GitExit;
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};
use uuid::Uuid;

use super::operation::{Checkout, Error, Owner, Result};
use super::repository::{Repository, TIMEOUT, safe_path, stdout};
use super::tools::text;

pub(super) async fn survey(pool: &Pool, owner: &Owner, tool: &str, args: &Value) -> Result<Value> {
    if args["project_id"]
        .as_str()
        .is_some_and(|id| id != owner.project.to_string())
    {
        return Err(Error::Denied);
    }
    let rows = pool.get().await.map_err(|_| Error::Store)?.query(
        "SELECT id,worktree_path,branch_name,base_branch,task_id,status,merge_state,created_at::text
         FROM worktrees WHERE project_id=$1 AND machine_id=$2 AND status IN ('active','merged')
         ORDER BY created_at DESC,id LIMIT 200",
        &[&owner.project,&owner.machine],
    ).await.map_err(|_|Error::Store)?;
    if tool == "predict_conflicts" {
        return predict(&rows, args).await;
    }
    let mut worktrees = Vec::new();
    for row in rows {
        let path: String = row.get(1);
        let base: Option<String> = row.get(3);
        let status: String = row.get(5);
        let mut entry = json!({"worktree_id":row.get::<_,Uuid>(0).to_string(),"branch":row.get::<_,Option<String>>(2),
            "base":base,"task_ref":row.get::<_,Option<Uuid>>(4).map(|id|id.to_string()),"status":status,
            "merge_state":row.get::<_,Option<String>>(6),"created_at":row.get::<_,String>(7)});
        if path.is_empty() || !Path::new(&path).exists() {
            entry["error"] = json!("worktree_path missing on disk");
            worktrees.push(entry);
            continue;
        }
        let repo = Repository::open(Path::new(&path), TIMEOUT).await?;
        let base = repo.target(base.as_deref().unwrap_or("main")).await?;
        let head = repo.oid("HEAD").await?;
        let range = format!("{base}...{head}");
        let counts = repo
            .text(&["rev-list", "--left-right", "--count", &range])
            .await?;
        let (behind, ahead) = counts.split_once('\t').ok_or(Error::Refused)?;
        let behind = behind.parse::<u64>().map_err(|_| Error::Refused)?;
        let ahead = ahead.parse::<u64>().map_err(|_| Error::Refused)?;
        if status == "merged" {
            if ahead == 0 {
                continue;
            }
            entry["reactivation_required"] = json!(true);
        }
        entry["commits_ahead"] = json!(ahead);
        entry["commits_behind"] = json!(behind);
        entry["divergence_commits"] = json!(ahead.checked_add(behind));
        let files = repo
            .text(&[
                "diff",
                "--name-only",
                "--no-ext-diff",
                "--no-textconv",
                &range,
            ])
            .await?;
        entry["files_touched"] = json!(files.lines().collect::<Vec<_>>());
        entry["last_commit_at"] = json!(repo.text(&["log", "-1", "--format=%cI", &head]).await?);
        worktrees.push(entry);
    }
    Ok(json!({"success":true,"worktrees":worktrees}))
}

async fn predict(rows: &[tokio_postgres::Row], args: &Value) -> Result<Value> {
    let ids = args["worktree_ids"].as_array().ok_or(Error::Refused)?;
    if ids.len() > 32 {
        return Err(Error::Refused);
    }
    let mut errors = Vec::new();
    let mut branches = Vec::new();
    for id in ids {
        let key = id.as_str().ok_or(Error::Refused)?;
        let selected = rows
            .iter()
            .filter(|r| r.get::<_, Uuid>(0).to_string().starts_with(key))
            .collect::<Vec<_>>();
        let [row] = selected.as_slice() else {
            let error = if selected.is_empty() {
                format!("Worktree '{key}' not found")
            } else {
                "Ambiguous worktree reference".into()
            };
            errors.push(json!({"worktree_id":key,"error":error}));
            continue;
        };
        let Some(branch) = row.get::<_, Option<String>>(2) else {
            errors.push(json!({"worktree_id":key,"error":"no branch"}));
            continue;
        };
        let base = args["target_branch"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| row.get(3))
            .unwrap_or_else(|| "main".into());
        let path = row.get::<_, String>(1);
        let repo = Repository::open(Path::new(&path), TIMEOUT).await?;
        let head = repo.target(&branch).await?;
        if repo.oid("HEAD").await? != head || repo.branch().await? != branch {
            return Err(Error::Refused);
        }
        branches.push((row.get::<_, Uuid>(0), branch, base, repo, head));
    }
    let mut pairs = Vec::new();
    let mut targets = Vec::new();
    for (i, (id, branch, base, repo, head)) in branches.iter().enumerate() {
        for (other, other_branch, _, _, other_head) in &branches[i + 1..] {
            if repo.target(other_branch).await? != *other_head {
                return Err(Error::Refused);
            }
            let mut result = simulation(repo, head, other_head).await?;
            result["a"] = json!(id.to_string());
            result["b"] = json!(other.to_string());
            pairs.push(result);
        }
        let target = repo.target(base).await?;
        let mut result = simulation(repo, &target, head).await?;
        result["worktree_id"] = json!(id.to_string());
        result["branch"] = json!(branch);
        result["target_branch"] = json!(base);
        targets.push(result);
    }
    Ok(json!({"success":true,"pairs":pairs,"target_predictions":targets,"errors":errors}))
}

async fn simulation(repo: &Repository, a: &str, b: &str) -> Result<Value> {
    let output = repo.merge_tree(a, b).await?;
    if output.status == GitExit::Code(0) {
        return Ok(json!({"clean":true,"conflict_files":[],"conflict_files_count":0}));
    }
    if output.status != GitExit::Code(1) {
        return Err(Error::Refused);
    }
    let response = String::from_utf8(output.stdout).map_err(|_| Error::Refused)?;
    let mut records = response.split_terminator('\0');
    let oid = records.next().ok_or(Error::Refused)?;
    if !matches!(oid.len(), 40 | 64) || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::Refused);
    }
    let mut conflicts = Vec::new();
    for name in records.take_while(|name| !name.is_empty()) {
        if !safe_path(name) {
            return Err(Error::Refused);
        }
        conflicts.push(name);
    }
    Ok(json!({"clean":false,"conflict_files":conflicts,"conflict_files_count":conflicts.len()}))
}

pub(super) async fn run(
    pool: &Pool,
    root: &Path,
    owner: &Owner,
    id: Uuid,
    tool: &str,
    args: &Value,
) -> Result<Value> {
    if tool == "verify_in_worktree" {
        return super::verification::verify(pool, root, owner, id, args).await;
    }
    let checkout = Checkout::open(pool, root, id, owner.project, Some(owner)).await?;
    checkout.transaction(async |tx| {
        let branch = checkout.lock(tx).await?;
        let repo = &checkout.repo;
        match tool {
            "inspect_merge_state" => {
                let merge = repo.marker("MERGE_HEAD").await?;
                let cherry = repo.marker("CHERRY_PICK_HEAD").await?;
                let rebase = repo.marker("rebase-merge").await? || repo.marker("rebase-apply").await?;
                let files = repo.conflict_paths().await?;
                let state = if merge {"merging"} else if cherry {"cherry-picking"} else if rebase {"rebasing"} else {"clean"};
                let mut reply = json!({"success":true,"state":state,"has_merge_head":merge,"has_cherry_pick_head":cherry,
                    "has_rebase_in_progress":rebase,"conflicted_files":files,"can_resume":state!="clean" || !files.is_empty(),
                    "active_resolution_id":null,"source_branch":null,"target_branch":null,"conflicts":[]});
                if let Some(row) = tx.query_opt(
                    "SELECT id,source_branch,target_branch FROM merge_resolutions WHERE worktree_id=$1 AND status='pending'
                     ORDER BY created_at DESC,id LIMIT 1",&[&id],
                ).await? {
                    let resolution:Uuid = row.get(0);
                    reply["active_resolution_id"] = json!(resolution.to_string());
                    reply["source_branch"] = json!(row.get::<_,String>(1));
                    reply["target_branch"] = json!(row.get::<_,String>(2));
                    let conflicts = tx.query(
                        "SELECT id,file_path,status,resolved_content IS NOT NULL FROM merge_conflicts WHERE resolution_id=$1 ORDER BY file_path",
                        &[&resolution],
                    ).await?;
                    reply["conflicts"] = json!(conflicts.iter().map(|c| json!({"conflict_id":c.get::<_,Uuid>(0).to_string(),"file_path":c.get::<_,String>(1),
                        "status":c.get::<_,String>(2),"has_resolved_content":c.get::<_,bool>(3)})).collect::<Vec<_>>());
                }
                Ok(reply)
            }
            "probe_branch_protection" => {
                let origin = repo.run(&["remote","get-url","origin"]).await?;
                if origin.status != GitExit::Code(0) || origin.stdout.is_empty() {
                    return Ok(json!({"success":false,"error":"No origin remote found"}));
                }
                let base:Option<String> = tx.query_one("SELECT base_branch FROM worktrees WHERE id=$1",&[&id]).await?.get(0);
                let branch = args["branch"].as_str().filter(|b|!b.is_empty()).or(base.as_deref()).unwrap_or("main");
                let origin = String::from_utf8(origin.stdout).map_err(|_| Error::Refused)?;
                let denied = repo.probe_local_origin(Path::new(origin.trim_end_matches('\n')),branch).await?;
                let error = match denied {
                    Some(true) => Some("Origin rejected a non-forced update"),
                    None => Some("Remote protection cannot be verified locally"),
                    Some(false) => None,
                };
                Ok(json!({"success":true,"branch":branch,"source":"push_dry_run",
                    "requires_pr":denied.unwrap_or(true),"protection_unknown":denied.is_none(),"error":error}))
            }
            "cherry_pick_into_worktree" | "merge_subset" => {
                repo.idle().await?;
                let head = repo.oid("HEAD").await?;
                if repo.branch().await? != branch { return Err(Error::Refused); }
                let index = repo.index().await?;
                if tool == "cherry_pick_into_worktree" {
                    let commits = args["commits"].as_array().ok_or(Error::Refused)?;
                    if commits.len() > 32 { return Err(Error::Refused); }
                    let mut targets = Vec::with_capacity(commits.len());
                    for value in commits {
                        let oid = value.as_str().filter(|oid|matches!(oid.len(),40|64) && oid.bytes().all(|b|b.is_ascii_hexdigit())).ok_or(Error::Refused)?;
                        if repo.oid(&format!("{oid}^{{commit}}")).await? != oid { return Err(Error::Refused); }
                        // Refuse root and merge commits before applying anything.
                        let parents = repo.text(&["rev-list","--parents","-1",oid]).await?;
                        if parents.split_ascii_whitespace().count()!=2 { return Err(Error::Refused); }
                        repo.preflight_pick(oid).await?;
                        targets.push(oid);
                    }
                    let mut expected = head;
                    let mut expected_index = index;
                    let mut stdout = Vec::new();
                    for oid in targets {
                        repo.preflight_pick(oid).await?;
                        repo.idle().await?;
                        if repo.oid("HEAD").await? != expected || repo.branch().await? != branch || repo.index().await? != expected_index { return Err(Error::Refused); }
                        let output = checkout.change(tx,&["cherry-pick","--no-gpg-sign","--",oid]).await?;
                        if output.status != GitExit::Code(0) {
                            if !repo.marker("CHERRY_PICK_HEAD").await? || repo.oid("CHERRY_PICK_HEAD").await? != oid {
                                return Err(Error::Refused);
                            }
                            checkout.lock(tx).await?;
                            return Ok(json!({"success":false,"error":"cherry-pick failed","conflicts":repo.conflict_paths().await?}));
                        }
                        if repo.oid("HEAD^1").await? != expected || repo.branch().await? != branch { return Err(Error::Refused); }
                        repo.idle().await?;
                        expected = repo.oid("HEAD").await?;
                        expected_index = repo.index().await?;
                        stdout.push(String::from_utf8(output.stdout).map_err(|_|Error::Refused)?.trim_end().to_owned());
                    }
                    checkout.lock(tx).await?;
                    Ok(json!({"success":true,"applied":commits,"stdout":stdout.join("\n")}))
                } else {
                    let source = text(args,"source_branch");
                    let target = repo.target(source).await?;
                    repo.preflight(&target).await?;
                    let paths = args["paths"].as_array().ok_or(Error::Refused)?.iter().map(|v|v.as_str().filter(|p|safe_path(p)).ok_or(Error::Refused)).collect::<Result<Vec<_>>>()?;
                    let names = repo.text(&["ls-tree","-r","-z","--name-only",&target]).await?;
                    let available = names.split_terminator('\0').collect::<std::collections::HashSet<_>>();
                    if paths.iter().any(|p|!available.contains(p)) {
                        return Err(Error::Refused);
                    }
                    let mut diff = vec!["diff","--no-ext-diff","--no-textconv","--name-only","-z",&head,&target,"--"];
                    diff.extend_from_slice(&paths);
                    let expected = repo.text(&diff).await?;
                    if expected.is_empty() || expected.split_terminator('\0').any(|p|!paths.contains(&p)) {
                        return Err(Error::Refused);
                    }
                    let mut command = vec!["checkout",&target,"--"];
                    command.extend_from_slice(&paths);
                    repo.idle().await?;
                    if repo.oid("HEAD").await? != head || repo.branch().await? != branch || repo.target(source).await? != target || repo.index().await? != index { return Err(Error::Refused); }
                    stdout(checkout.change(tx,&command).await?)?;
                    let staged = repo.text(&["diff","--cached","--name-only","-z"]).await?;
                    if staged != expected || !repo.text(&["diff","--name-only","--no-ext-diff","--no-textconv"]).await?.is_empty() { return Err(Error::Refused); }
                    let after = repo.index().await?;
                    let message = args["commit_message"].as_str().map(str::to_owned).unwrap_or_else(||format!("merge subset from {source}: {}",paths.join(", ")));
                    repo.preflight(&target).await?;
                    if repo.oid("HEAD").await? != head || repo.branch().await? != branch || repo.target(source).await? != target || repo.index().await? != after || repo.status().await?.iter().any(|s|!s.starts_with("A ") && !s.starts_with("M ")) { return Err(Error::Refused); }
                    stdout(checkout.change(tx,&["commit","--no-verify","--no-gpg-sign","-m",&message]).await?)?;
                    if repo.oid("HEAD^1").await? != head || repo.branch().await? != branch || repo.target(source).await? != target { return Err(Error::Refused); }
                    repo.idle().await?;
                    checkout.lock(tx).await?;
                    Ok(json!({"success":true,"paths":paths,"source_branch":source,"commit_sha":repo.oid("HEAD").await?}))
                }
            }
            _ => Err(Error::Refused),
        }
    }).await
}
