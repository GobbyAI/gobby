//! The dormant `gobby-tasks-ops` `land_commit` (`mcp_proxy/tools/tasks/_landing.py:172-233`,
//! `tasks/land_commit.py::land_candidate`).
//!
//! Oracles: the descriptor and twelve answers come from the recorded `tasks_mcp_*land_commit*`
//! cases, compared as text so the key order counts. The other rows mirror
//! `tests/tasks/test_land_commit.py`, `test_landing_integrity.py`, `test_direct_landing.py`,
//! `test_declarative_landing.py` and `test_landing_authority.py`. The recorded landing predates
//! the worktree mark, so its keys come from `_mark_task_worktree`.
//!
//! Every landing runs real Git in a temporary checkout. A `git` on the runner's own `PATH` runs
//! queued scripts around a chosen subcommand, which stands in for racing writers. Each row leaves
//! the tool one free pool connection, so a call that needs a second one under the lock fails.
#![cfg(unix)]

mod support;

#[path = "land_commit_tool/authority.rs"]
mod authority;

#[path = "land_commit_tool/lease.rs"]
mod lease;

#[path = "land_commit_tool/recovery.rs"]
mod recovery;

use std::cell::Cell;
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use gobby_core::mcp::{ToolCaller, ToolContext, ToolRegistry};
use gobby_core::postgres_pool::{DedicatedSession, Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_core::{config::landing_worktree_limits::CheckoutExpiryOwner, daemon_git::DaemonGit};
use gobby_tasks::closure::{
    ClosureDecision, ClosureEvaluationError, ClosureEvaluator, ClosureSnapshot,
};
use gobby_tasks::landing::{
    LandCandidateServices, LandedIndex, LandedPaths, LandingMessages, MessageNotStored,
};
use gobby_tasks::landing_freeze::{FreezeRequest, freeze_path, write_freeze};
use gobby_tasks::mcp::{compose, land_commit_candidate_fragments, read_fragments, write_fragments};
use serde_json::{Value, json};
use tokio_postgres::Client;
use uuid::Uuid;

use support::{FOREIGN_PROJECT, PROJECT, with_database_url};

const OPS: &str = "gobby-tasks-ops";
const TOOL: &str = "land_commit";
/// The deployment whose lease the landing runs under, first at epoch 1.
const LEASE: &str = "land-commit-tool-test";
const UNREACHABLE: &str = "postgresql://test@127.0.0.1:1/test";
const MACHINE: &str = "7f000000-0000-4000-8000-000000000001";
const AWAY_MACHINE: &str = "7f000000-0000-4000-8000-000000000002";
/// Claims every landing task and may land it.
const LANDER: &str = "7f000000-0000-4000-8000-0000000000a1";
const CREATOR: &str = "7f000000-0000-4000-8000-0000000000a2";
const DELEGATOR: &str = "7f000000-0000-4000-8000-0000000000a3";
/// May land, and claims nothing.
const OTHER: &str = "7f000000-0000-4000-8000-0000000000a4";
/// May land, from another machine.
const AWAY: &str = "7f000000-0000-4000-8000-0000000000a5";
/// Has a definition without `land_tasks`.
const PLAIN: &str = "7f000000-0000-4000-8000-0000000000a6";
/// May land, in the foreign project.
const STRANGER: &str = "7f000000-0000-4000-8000-0000000000a7";

const PATH_GRANT: &str = "Path grant required.";
const GIT: &str = "/usr/bin/git";

macro_rules! contract {
    ($name:literal) => {
        serde_json::from_str::<Value>(include_str!(concat!(
            "../../../tests/contracts/v3/",
            $name,
            ".json"
        )))
        .expect("recorded case")
    };
}

/// The tool's bare answer in a recorded case, for the candidate `sha`. The REST route adds
/// `success` around it.
fn recorded(case: &Value, sha: &str) -> Value {
    let candidate = case["invocation"]["arguments"]["commit_sha"]
        .as_str()
        .expect("recorded candidate");
    let response = case["response"].to_string().replace(candidate, sha);
    let mut response: Value = serde_json::from_str(&response).expect("recorded response");
    if response["success"] == true {
        return response["result"].take();
    }
    response
        .as_object_mut()
        .expect("recorded refusal")
        .shift_remove("success");
    response
}

/// Judges by its policy, and keeps every snapshot it was shown.
struct Policy {
    judge: Mutex<Judge>,
    snapshots: Mutex<Vec<ClosureSnapshot>>,
}

#[derive(Clone, Copy)]
enum Judge {
    Allow,
    /// Blocks unless the definition's integration paths cover the candidate.
    PathGrant,
    Block(&'static str),
}

impl ClosureEvaluator for Policy {
    fn evaluate<'a>(
        &'a self,
        snapshot: &'a ClosureSnapshot,
        _agent: &'a Value,
        _rules: &'a [Value],
    ) -> BoxFut<'a, Result<ClosureDecision, ClosureEvaluationError>> {
        let blockers = match *self.judge.lock().unwrap() {
            Judge::PathGrant
                if snapshot.facts.get("integration_path_grant") != Some(&json!(true)) =>
            {
                vec![PATH_GRANT.to_owned()]
            }
            Judge::Block(reason) => vec![reason.to_owned()],
            Judge::Allow | Judge::PathGrant => Vec::new(),
        };
        let mut snapshots = self.snapshots.lock().unwrap();
        snapshots.push(snapshot.clone());
        let decision = ClosureDecision {
            allowed: blockers.is_empty(),
            blockers,
            policy_revision: "policy-1".to_owned(),
            snapshot_revision: format!("snapshot-{}", snapshots.len()),
        };
        Box::pin(async move { Ok(decision) })
    }
}

type Refreshed = (PathBuf, Uuid, String, BTreeSet<String>);

#[derive(Default)]
struct Index(Mutex<Vec<Refreshed>>);

impl LandedIndex for Index {
    fn refresh<'a>(&'a self, landed: LandedPaths<'a>) -> BoxFut<'a, ()> {
        self.0.lock().unwrap().push((
            landed.checkout.to_owned(),
            landed.project,
            landed.commit.to_owned(),
            landed.paths.clone(),
        ));
        Box::pin(async {})
    }
}

/// Stored messages as (from, to, content). `refused` is the one recipient it cannot store for.
#[derive(Default)]
struct Messages {
    stored: Mutex<Vec<(String, String, String)>>,
    refused: Mutex<Option<&'static str>>,
}

impl LandingMessages for Messages {
    fn store<'a>(
        &'a self,
        from: Uuid,
        to: Uuid,
        content: &'a str,
    ) -> BoxFut<'a, Result<(), MessageNotStored>> {
        let to = to.to_string();
        let outcome = if *self.refused.lock().unwrap() == Some(to.as_str()) {
            Err(MessageNotStored)
        } else {
            self.stored
                .lock()
                .unwrap()
                .push((from.to_string(), to, content.to_owned()));
            Ok(())
        };
        Box::pin(async move { outcome })
    }
}

/// A temporary directory, removed on drop.
struct Temp(PathBuf);

impl Temp {
    fn new() -> Result<Self> {
        let root = std::env::temp_dir().join(format!("gobby-land-commit-tool-{}", Uuid::new_v4()));
        fs::create_dir(&root)?;
        Ok(Self(root.canonicalize()?))
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The `git` the tool finds on its `PATH`. It records each fast-forward and runs the scripts
/// armed for the n-th run of a subcommand.
struct Shim(PathBuf);

#[derive(Clone, Copy)]
enum When {
    Before,
    After,
}

impl Shim {
    fn new(root: &Path) -> Result<Self> {
        let state = root.join("shim");
        fs::create_dir_all(state.join("bin"))?;
        let script = state.join("bin/git");
        fs::write(
            &script,
            format!(
                r#"#!/bin/sh
q='{}'
# The runner names the directory first: git -C <dir> <subcommand> ...
if [ "$1" = -C ]; then
  command=$3 option=$4 target=$5
else
  command=$1 option=$2 target=$3
fi
if [ "$command $option" = 'merge --ff-only' ]; then
  printf '%s\n' "$target" >>"$q/targets"
  printf '%s|%s|%s\n' "$GIT_REFLOG_ACTION" "$GOBBY_LAND_COMMIT" "$LC_ALL" >>"$q/environment"
fi
[ -d "$q/armed" ] || exec {GIT} "$@"
echo >>"$q/armed/$command"
n=$(($(wc -l <"$q/armed/$command")))
run() {{
  [ -f "$1.script" ] || return 0
  mv "$1.script" "$1.ran"
  (unset GIT_REFLOG_ACTION GOBBY_LAND_COMMIT; . "$1.ran") >/dev/null 2>&1
}}
run "$q/armed/$command.before.$n"
{GIT} "$@"
code=$?
run "$q/armed/$command.after.$n"
exit $code
"#,
                state.display()
            ),
        )?;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
        Ok(Self(state))
    }

    /// Replaces every armed script with these: subcommand, run counted from one, and shell.
    fn arm(&self, scripts: &[(&str, usize, When, String)]) -> Result<()> {
        self.disarm()?;
        fs::create_dir(self.0.join("armed"))?;
        for (command, run, when, script) in scripts {
            let when = match when {
                When::Before => "before",
                When::After => "after",
            };
            fs::write(
                self.0.join(format!("armed/{command}.{when}.{run}.script")),
                format!("{script}\n"),
            )?;
        }
        Ok(())
    }

    /// Drops the armed scripts. One that never ran means the row tested nothing, so it fails.
    fn disarm(&self) -> Result<()> {
        let armed = self.0.join("armed");
        if !armed.exists() {
            return Ok(());
        }
        let mut unspent = Vec::new();
        for entry in fs::read_dir(&armed)? {
            let path = entry?.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "script")
            {
                unspent.push(path.file_stem().context("a script name")?.to_owned());
            }
        }
        fs::remove_dir_all(armed)?;
        ensure!(
            unspent.is_empty(),
            "armed git scripts never ran: {unspent:?}"
        );
        Ok(())
    }

    /// The lines of a record since the last call.
    fn take(&self, record: &str) -> Result<Vec<String>> {
        let path = self.0.join(record);
        if !path.exists() {
            return Ok(Vec::new());
        }
        let lines = fs::read_to_string(&path)?
            .lines()
            .map(str::to_owned)
            .collect();
        fs::remove_file(path)?;
        Ok(lines)
    }
}

struct Task {
    id: String,
    seq: i32,
    title: String,
}

struct Receipt {
    id: String,
    author: String,
    text: String,
    body: Value,
}

/// The seeded hub and a checkout of [`PROJECT`] on branch `trunk` with one commit.
struct World {
    client: Client,
    registry: ToolRegistry,
    pool: Arc<Pool>,
    /// One of the pool's two connections, so the tool has a single free one.
    _held: DedicatedSession,
    policy: Arc<Policy>,
    index: Arc<Index>,
    messages: Arc<Messages>,
    shim: Shim,
    repo: PathBuf,
    base: String,
    next: Cell<i32>,
    temp: Arc<Temp>,
}

impl World {
    async fn new(
        client: Client,
        url: &str,
        checkout_expiry_owner: CheckoutExpiryOwner,
    ) -> Result<Self> {
        let temp = Arc::new(Temp::new()?);
        seed(&client).await?;
        let pool = Arc::new(pool(url)?.with_fence(WriteFence::new(LEASE, 1)));
        let policy = Arc::new(Policy {
            judge: Mutex::new(Judge::Allow),
            snapshots: Mutex::default(),
        });
        let index = Arc::new(Index::default());
        let messages = Arc::new(Messages::default());
        let shim = Shim::new(&temp.0)?;
        let search = format!("{}:/usr/bin:/bin", shim.0.join("bin").display());
        let services = LandCandidateServices {
            config: tokio::sync::watch::channel(gobby_core::family::ConfigEpoch::unpublished()).1,
            checkout_expiry_owner,
            git: Arc::new(DaemonGit::with_environment([
                ("PATH", search.as_str()),
                ("HOME", temp.0.to_str().context("UTF-8")?),
                ("GIT_CONFIG_NOSYSTEM", "1"),
                ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ])),
            machine: Uuid::parse_str(MACHINE)?,
            evaluator: Arc::clone(&policy) as Arc<dyn ClosureEvaluator>,
            index: Arc::clone(&index) as Arc<dyn LandedIndex>,
            messages: Arc::clone(&messages) as Arc<dyn LandingMessages>,
            publisher: None,
        };
        let mut world = Self {
            _held: pool.dedicated_session().await?,
            registry: ToolRegistry::new(compose(land_commit_candidate_fragments(
                Arc::clone(&pool),
                services,
            )))?,
            pool,
            client,
            policy,
            index,
            messages,
            shim,
            repo: PathBuf::new(),
            base: String::new(),
            next: Cell::new(100),
            temp,
        };
        world.fresh().await?;
        Ok(world)
    }

    /// Starts over with a new checkout, so one hub serves a table of histories.
    async fn fresh(&mut self) -> Result<()> {
        self.shim.disarm()?;
        self.repo = self.temp.0.join(format!("repo-{}", Uuid::new_v4()));
        fs::create_dir(&self.repo)?;
        self.git(&["init", "-q", "-b", "trunk"])?;
        self.git(&["config", "user.name", "Landing"])?;
        self.git(&["config", "user.email", "landing@example.invalid"])?;
        self.base = self.direct(&[("README.md", "base\n")])?;
        // A project's machine holds each branch in one worktree row.
        self.client.execute("DELETE FROM worktrees", &[]).await?;
        self.bind(&self.repo).await
    }

    /// Records `path` as this machine's checkout of the project.
    async fn bind(&self, path: &Path) -> Result<()> {
        self.client
            .execute(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path)
                 VALUES ($1::text::uuid, $2::text::uuid, $3)
                 ON CONFLICT (machine_id, project_id) DO UPDATE SET root_path = $3",
                &[&MACHINE, &PROJECT, &path.to_str()],
            )
            .await?;
        Ok(())
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        git(&self.repo, None, args)
    }

    /// Moves trunk to `sha` with this reflog message.
    fn landed_as(&self, action: &str, sha: &str) -> Result<()> {
        git(&self.repo, Some(action), &["merge", "-q", "--ff-only", sha])?;
        Ok(())
    }

    fn tip(&self) -> Result<String> {
        self.git(&["rev-parse", "refs/heads/trunk"])
    }

    fn read(&self, path: &str) -> Result<String> {
        Ok(fs::read_to_string(self.repo.join(path))?)
    }

    fn write(&self, path: &str, contents: &str) -> Result<()> {
        let path = self.repo.join(path);
        fs::create_dir_all(path.parent().context("parent")?)?;
        Ok(fs::write(path, contents)?)
    }

    /// Commits `files` on a new branch from `base`, and returns to trunk.
    fn candidate(&self, branch: &str, files: &[(&str, &str)], base: &str) -> Result<String> {
        self.git(&["switch", "-q", "-c", branch, base])?;
        let sha = self.commit(branch, files)?;
        self.git(&["switch", "-q", "trunk"])?;
        Ok(sha)
    }

    /// Commits `files` on trunk, as another writer does.
    fn direct(&self, files: &[(&str, &str)]) -> Result<String> {
        self.commit("direct commit", files)
    }

    fn commit(&self, subject: &str, files: &[(&str, &str)]) -> Result<String> {
        for (path, contents) in files {
            self.write(path, contents)?;
            self.git(&["add", "--", path])?;
        }
        self.git(&["commit", "-q", "-m", subject])?;
        self.git(&["rev-parse", "HEAD"])
    }

    /// An open task that links `commits`, claimed by [`LANDER`].
    async fn task(&self, commits: &[&str]) -> Result<Task> {
        let seq = self.next.get();
        self.next.set(seq + 1);
        let task = Task {
            id: Uuid::new_v4().to_string(),
            seq,
            title: format!("Landing {seq}"),
        };
        self.client
            .execute(
                "INSERT INTO tasks
                    (id, project_id, title, priority, seq_num, path_cache, commits,
                     claimed_by_session_id, created_in_session_id, delegated_by_session_id)
                 VALUES ($1::text::uuid, $2::text::uuid, $3, 2, $4, $4::integer::text, $5,
                    $6::text::uuid, $7::text::uuid, $8::text::uuid)",
                &[
                    &task.id,
                    &PROJECT,
                    &task.title,
                    &task.seq,
                    &json!(commits),
                    &LANDER,
                    &CREATOR,
                    &DELEGATOR,
                ],
            )
            .await?;
        Ok(task)
    }

    async fn link(&self, task: &Task, commits: &[&str]) -> Result<()> {
        self.client
            .execute(
                "UPDATE tasks SET commits = $2, updated_at = clock_timestamp()
                 WHERE id = $1::text::uuid",
                &[&task.id, &json!(commits)],
            )
            .await?;
        Ok(())
    }

    /// Stores `definition` over the fixture `name`.
    async fn define(&self, name: &str, definition: Value) -> Result<()> {
        let changed = self
            .client
            .execute(
                "UPDATE agent_definitions SET definition_json = $2, updated_at = clock_timestamp()
                 WHERE name = $1",
                &[&name, &definition],
            )
            .await?;
        ensure!(changed == 1, "one definition is named {name}");
        Ok(())
    }

    fn judge(&self, judge: Judge) {
        *self.policy.judge.lock().unwrap() = judge;
    }

    async fn land(&self, task: &Task, sha: &str) -> Result<Value> {
        self.land_as(LANDER, task, sha).await
    }

    async fn land_as(&self, caller: &str, task: &Task, sha: &str) -> Result<Value> {
        let args = json!({"task_id": format!("#{}", task.seq), "commit_sha": sha});
        call(&self.registry, session(caller), args).await
    }

    /// Lands while the tool waits before its n-th run of `command`, and runs `change` there.
    async fn land_during(
        &self,
        task: &Task,
        sha: &str,
        when: (&str, usize),
        change: impl AsyncFnOnce(&Self) -> Result<()>,
    ) -> Result<Value> {
        let (command, run) = when;
        self.land_around(task, sha, (command, run, When::Before), change)
            .await
    }

    /// Lands while the tool waits on one side of its n-th run of `command`, and runs `change`
    /// there.
    async fn land_around(
        &self,
        task: &Task,
        sha: &str,
        (command, run, when): (&str, usize, When),
        change: impl AsyncFnOnce(&Self) -> Result<()>,
    ) -> Result<Value> {
        let (reached, go) = (self.shim.0.join("reached"), self.shim.0.join("go"));
        let wait = format!(
            "touch '{}'; while [ ! -e '{}' ]; do sleep 0.01; done",
            reached.display(),
            go.display()
        );
        self.shim.arm(&[(command, run, when, wait)])?;
        let (answer, changed) = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(self.land(task, sha), async {
                let mut outcome = Err(anyhow::anyhow!("the landing never ran git {command}"));
                for _ in 0..500 {
                    if reached.exists() {
                        outcome = change(self).await;
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                fs::write(&go, "")?;
                outcome
            })
        })
        .await?;
        self.shim.disarm()?;
        let _ = fs::remove_file(&reached);
        fs::remove_file(&go)?;
        changed?;
        answer
    }

    async fn receipts(&self, task: &Task) -> Result<Vec<Receipt>> {
        self.client
            .query(
                "SELECT id::text, author, body FROM task_comments
                 WHERE task_id = $1::text::uuid AND author_type = 'close_receipt'
                 ORDER BY created_at, id",
                &[&task.id],
            )
            .await?
            .iter()
            .map(|row| {
                let text: String = row.get(2);
                Ok(Receipt {
                    id: row.get(0),
                    author: row.get(1),
                    body: serde_json::from_str(&text)?,
                    text,
                })
            })
            .collect()
    }

    /// The task's single landing receipt.
    async fn receipt(&self, task: &Task) -> Result<Receipt> {
        let mut receipts = self.receipts(task).await?;
        ensure!(receipts.len() == 1, "{} receipts", receipts.len());
        receipts.pop().context("a receipt")
    }

    /// Refuses or admits receipt writes, as a hub that fails after the ref moved does.
    async fn receipts_fail(&self, fail: bool) -> Result<()> {
        let statement = if fail {
            "CREATE FUNCTION refuse_receipt() RETURNS trigger LANGUAGE plpgsql AS
                $$ BEGIN RAISE EXCEPTION 'receipt refused'; END $$;
             CREATE TRIGGER refuse_receipt BEFORE INSERT ON task_comments
                FOR EACH ROW WHEN (NEW.author_type = 'close_receipt')
                EXECUTE FUNCTION refuse_receipt();"
        } else {
            "DROP TRIGGER refuse_receipt ON task_comments; DROP FUNCTION refuse_receipt();"
        };
        Ok(self.client.batch_execute(statement).await?)
    }

    /// Whether the task is escalated, its reason and its claim.
    async fn escalation(&self, task: &Task) -> Result<(bool, Option<String>, Option<String>)> {
        let row = self
            .client
            .query_one(
                "SELECT is_escalated, escalation_reason, claimed_by_session_id::text FROM tasks
                 WHERE id = $1::text::uuid",
                &[&task.id],
            )
            .await?;
        Ok((row.get(0), row.get(1), row.get(2)))
    }

    fn common(&self) -> PathBuf {
        self.repo.join(".git")
    }

    fn freeze(&self, task: Option<&str>) -> Result<()> {
        write_freeze(
            &self.common(),
            FreezeRequest {
                on: true,
                reason: "release hold",
                session_id: CREATOR,
                task_id: task,
            },
        )?;
        Ok(())
    }

    fn thaw(&self) -> Result<()> {
        Ok(fs::remove_file(freeze_path(&self.common()))?)
    }

    /// Takes the landing lock by its Python key on the test's own connection.
    async fn lock(&self) -> Result<bool> {
        self.locking("pg_try_advisory_lock").await
    }

    async fn unlock(&self) -> Result<bool> {
        self.locking("pg_advisory_unlock").await
    }

    async fn locking(&self, function: &str) -> Result<bool> {
        Ok(self
            .client
            .query_one(
                &format!("SELECT {function}(hashtext($1))"),
                &[&format!("main_checkout_landing:{PROJECT}")],
            )
            .await?
            .get(0))
    }
}

fn git(cwd: &Path, action: Option<&str>, args: &[&str]) -> Result<String> {
    let mut command = Command::new(GIT);
    command
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("LC_ALL", "C")
        .current_dir(cwd)
        .args(args);
    if let Some(action) = action {
        command.env("GIT_REFLOG_ACTION", action);
    }
    let output = command.output()?;
    ensure!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
}

/// A landing definition with this name, these capabilities and direct integration paths.
fn definition(name: &str, capabilities: &[&str], paths: &[&str], scope: Value) -> Value {
    json!({
        "name": name,
        "prompts": {"agent": "landing fixture"},
        "workflows": {"rule_selectors": {}},
        "capabilities": capabilities,
        "direct_integration_commit_paths": paths,
        "task_land_scope": scope,
    })
}

const DIRECT: [&str; 2] = ["land_tasks", "direct_integration_commit"];

async fn seed(client: &Client) -> Result<()> {
    client
        .batch_execute(&format!(
            "WITH owner AS (
                INSERT INTO users (id, email, name, password_hash)
                VALUES (gen_random_uuid(), 'land-commit@example.invalid', 'land commit', 'unused')
                RETURNING id
             )
             INSERT INTO machines (id, hostname, owner_user_id)
             SELECT machine.id::uuid, machine.name, owner.id
             FROM owner, (VALUES ('{MACHINE}', 'current'), ('{AWAY_MACHINE}', 'away'))
                  AS machine(id, name);
             INSERT INTO sessions
                (id, external_id, machine_id, source, project_id, status, seq_num)
             VALUES
                ('{LANDER}', 'land-lander', '{MACHINE}', 'codex', '{PROJECT}', 'active', 1),
                ('{CREATOR}', 'land-creator', '{MACHINE}', 'codex', '{PROJECT}', 'active', 2),
                ('{DELEGATOR}', 'land-delegator', '{MACHINE}', 'codex', '{PROJECT}', 'active', 3),
                ('{OTHER}', 'land-other', '{MACHINE}', 'codex', '{PROJECT}', 'active', 4),
                ('{AWAY}', 'land-away', '{AWAY_MACHINE}', 'codex', '{PROJECT}', 'active', 5),
                ('{PLAIN}', 'land-plain', '{MACHINE}', 'codex', '{PROJECT}', 'active', 6),
                ('{STRANGER}', 'land-stranger', '{MACHINE}', 'codex', '{FOREIGN_PROJECT}',
                 'active', 1);"
        ))
        .await?;
    client
        .execute(
            "INSERT INTO deployment_runtime
                (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ($1, 1, 'fixture')",
            &[&LEASE],
        )
        .await?;
    let definitions = [
        (
            PROJECT,
            definition("fixture-lander", &DIRECT, &["**"], json!({})),
        ),
        (
            PROJECT,
            definition("fixture-other", &["land_tasks"], &[], json!({})),
        ),
        (PROJECT, definition("fixture-plain", &[], &[], json!({}))),
        (
            FOREIGN_PROJECT,
            definition("fixture-stranger", &DIRECT, &["**"], json!({})),
        ),
    ];
    for (project, definition) in definitions {
        client
            .execute(
                "INSERT INTO agent_definitions (id, project_id, name, definition_json, enabled)
                 VALUES (gen_random_uuid(), $1::text::uuid, $2, $3, true)",
                &[&project, &definition["name"].as_str(), &definition],
            )
            .await?;
    }
    for (session, name) in [
        (LANDER, "fixture-lander"),
        (OTHER, "fixture-other"),
        (AWAY, "fixture-other"),
        (PLAIN, "fixture-plain"),
        (STRANGER, "fixture-stranger"),
    ] {
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables)
                 VALUES ($1::text::uuid, $2)",
                &[&session, &json!({"_agent_type": name})],
            )
            .await?;
    }
    Ok(())
}

fn pool(url: &str) -> Result<Pool> {
    Ok(Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-land-commit-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?)
}

/// A call dispatched for `session`, verified as it.
fn session(session: &str) -> ToolContext {
    let project = if session == STRANGER {
        FOREIGN_PROJECT
    } else {
        PROJECT
    };
    ToolContext {
        session_id: Some(session.to_owned()),
        project_id: Some(project.to_owned()),
        machine_id: Some(MACHINE.to_owned()),
        caller: Some(ToolCaller::Session {
            session_id: session.to_owned(),
            project_id: project.to_owned(),
            user_id: None,
        }),
        ..ToolContext::default()
    }
}

async fn call(registry: &ToolRegistry, context: ToolContext, args: Value) -> Result<Value> {
    registry
        .call(OPS, TOOL, context, args)
        .await
        .map_err(|error| anyhow::anyhow!("{TOOL}: {error}"))
}

fn with_world(test: impl AsyncFnOnce(World) -> Result<()>) -> Result<()> {
    with_expiry_owner(CheckoutExpiryOwner::Native, test)
}

fn with_expiry_owner(
    owner: CheckoutExpiryOwner,
    test: impl AsyncFnOnce(World) -> Result<()>,
) -> Result<()> {
    with_database_url(async |client, url| {
        let world = World::new(client, &url, owner).await?;
        // The row consumes its world; the directory stays for the last check of the shim.
        let temp = Arc::clone(&world.temp);
        test(world).await?;
        Shim(temp.0.join("shim")).disarm()
    })
}

/// The tool on a hub that cannot be reached.
fn unreachable_registry(others: bool) -> Result<ToolRegistry> {
    let pool = Arc::new(pool(UNREACHABLE)?);
    let services = LandCandidateServices {
        config: tokio::sync::watch::channel(gobby_core::family::ConfigEpoch::unpublished()).1,
        checkout_expiry_owner: CheckoutExpiryOwner::current(),
        git: Arc::new(DaemonGit::new()),
        machine: Uuid::parse_str(MACHINE)?,
        evaluator: Arc::new(Policy {
            judge: Mutex::new(Judge::Allow),
            snapshots: Mutex::default(),
        }),
        index: Arc::new(Index::default()),
        messages: Arc::new(Messages::default()),
        publisher: None,
    };
    let mut fragments = land_commit_candidate_fragments(Arc::clone(&pool), services);
    if others {
        fragments.extend(read_fragments(pool));
    }
    Ok(ToolRegistry::new(compose(fragments))?)
}

/// The refusal of a candidate that classified as `class`, before any `message` or escalation.
fn refused(sha: &str, class: &str, shared: &[&str], blockers: &[&str]) -> Value {
    json!({
        "landed": false,
        "commit_sha": sha,
        "activation_class": class,
        "shared_paths": shared,
        "missing_schema_carriers": [],
        "blockers": blockers,
        "error": blockers[0],
    })
}

fn conflict_reason(sha: &str, blocker: &str, shared: &str) -> String {
    format!(
        "{{\"kind\": \"landing_conflict\", \"commit_sha\": \"{sha}\", \"blockers\": \
         [\"{blocker}\"], \"shared_paths\": [{shared}]}}"
    )
}

#[test]
fn descriptor_matches_python_and_stays_dormant() -> Result<()> {
    let unreachable = Arc::new(pool(UNREACHABLE)?);
    let mut production = read_fragments(Arc::clone(&unreachable));
    production.extend(write_fragments(unreachable));
    let production = ToolRegistry::new(compose(production))?;
    assert!(production.tool(OPS, TOOL).is_none(), "{TOOL} is dormant");

    // Contributed first: the place in the listing comes from the slot.
    let registry = unreachable_registry(true)?;
    let listing = contract!("tasks_mcp_list_tools_gobby_tasks_ops");
    let listing = listing["response"]["result"]["structuredContent"]["tools"]
        .as_array()
        .context("recorded tools")?;
    let actual: Vec<&str> = registry.tools(OPS).map(|tool| tool.name()).collect();
    let expected: Vec<&str> = listing
        .iter()
        .filter_map(|entry| entry["name"].as_str())
        .filter(|name| actual.contains(name))
        .collect();
    assert_eq!(actual, expected);

    let tool = registry.tool(OPS, TOOL).context("the landing tool")?;
    let schema = contract!("tasks_mcp_schema_land_commit");
    let schema = &schema["response"]["result"]["structuredContent"]["tool"];
    assert_eq!(json!(tool.description()), schema["description"]);
    assert_eq!(
        tool.input_schema().to_string(),
        schema["inputSchema"].to_string()
    );
    let brief = listing
        .iter()
        .find(|entry| entry["name"] == TOOL)
        .context("the recorded listing entry")?;
    assert_eq!(json!(tool.brief()), brief["brief"]);
    Ok(())
}

#[test]
fn a_call_without_a_session_is_refused_before_any_read() -> Result<()> {
    let case = contract!("tasks_mcp_land_commit_session_required");
    let args = case["invocation"]["arguments"].clone();
    let sha = args["commit_sha"].as_str().context("candidate")?.to_owned();
    let answer = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(call(
            &unreachable_registry(false)?,
            ToolContext::default(),
            args,
        ))?;
    assert_eq!(answer.to_string(), recorded(&case, &sha).to_string());
    Ok(())
}

#[test]
fn refusals_match_the_recorded_answers_and_move_nothing() -> Result<()> {
    with_world(async |world| {
        let sha = world.candidate("lane", &[("synthetic/change.txt", "change\n")], &world.base)?;
        let task = world.task(&[&sha[..12]]).await?;
        let unmoved = async |answer: Value, case: Value, sha: &str| -> Result<()> {
            let name = case["name"].as_str().unwrap_or_default().to_owned();
            assert_eq!(
                answer.to_string(),
                recorded(&case, sha).to_string(),
                "{name}"
            );
            assert_eq!(world.tip()?, world.base, "{name}");
            assert_eq!(world.shim.take("targets")?, [""; 0], "{name}");
            assert!(world.receipts(&task).await?.is_empty(), "{name}");
            assert_eq!(
                world.escalation(&task).await?,
                (false, None, Some(LANDER.to_owned())),
                "{name}"
            );
            Ok(())
        };

        let invalid = "synthetic-missing-commit";
        let answer = world.land(&task, invalid).await?;
        unmoved(
            answer,
            contract!("tasks_mcp_land_commit_invalid_commit_sha"),
            invalid,
        )
        .await?;

        let missing = "1".repeat(40);
        let answer = world.land(&task, &missing).await?;
        unmoved(
            answer,
            contract!("tasks_mcp_land_commit_candidate_unresolved"),
            &missing,
        )
        .await?;

        let other = world.candidate("other", &[("synthetic/other.txt", "x\n")], &world.base)?;
        let answer = world.land(&task, &other).await?;
        unmoved(
            answer,
            contract!("tasks_mcp_land_commit_candidate_not_linked"),
            &other,
        )
        .await?;

        for caller in [PLAIN, AWAY] {
            let answer = world.land_as(caller, &task, &sha).await?;
            unmoved(
                answer,
                contract!("tasks_mcp_land_commit_landing_authority_required"),
                &sha,
            )
            .await?;
        }

        world.freeze(None)?;
        let answer = world.land(&task, &sha).await?;
        unmoved(
            answer,
            contract!("tasks_mcp_land_commit_landing_frozen"),
            &sha,
        )
        .await?;
        world.thaw()?;

        world.git(&["switch", "-q", "--detach", "trunk"])?;
        let answer = world.land(&task, &sha).await?;
        unmoved(
            answer,
            contract!("tasks_mcp_land_commit_main_checkout_detached"),
            &sha,
        )
        .await?;
        Ok(())
    })
}

#[test]
fn an_untracked_file_in_the_way_matches_the_recorded_refusal() -> Result<()> {
    with_world(async |world| {
        let sha = world.candidate("lane", &[("synthetic/change.txt", "change\n")], &world.base)?;
        let task = world.task(&[&sha]).await?;
        world.write("synthetic/change.txt", "uncommitted\n")?;
        let answer = world.land(&task, &sha).await?;
        assert_eq!(
            answer.to_string(),
            recorded(&contract!("tasks_mcp_land_commit_checkout_dirty"), &sha).to_string()
        );
        assert_eq!(world.tip()?, world.base);
        assert_eq!(world.read("synthetic/change.txt")?, "uncommitted\n");
        Ok(())
    })
}

/// The recorded answer, plus the worktree mark, the receipt, the messages and the index refresh.
#[test]
fn a_fast_forward_lands_the_exact_candidate() -> Result<()> {
    with_world(async |world| {
        let sha = world.candidate("lane", &[("synthetic/change.txt", "change\n")], &world.base)?;
        let task = world.task(&[&sha[..12]]).await?;
        // Git resolves the candidate in any case, and with surrounding space.
        let answer = world
            .land(&task, &format!(" {} ", sha.to_uppercase()))
            .await?;

        let receipt = world.receipt(&task).await?;
        let mut expected = recorded(&contract!("tasks_mcp_land_commit_ok"), &sha);
        expected["admission_policy_revision"] = json!("policy-1");
        expected["admission_snapshot_revision"] = json!("snapshot-1");
        expected["receipt_id"] = json!(receipt.id);
        expected["landed_by_session_id"] = json!(LANDER);
        // Current-contract witness: Python has answered this key since 6fb596f2e5, after the
        // recording was taken.
        expected["worktree_merged"] = json!(false);
        assert_eq!(answer.to_string(), expected.to_string());
        assert_eq!(world.tip()?, sha);
        assert_eq!(world.read("synthetic/change.txt")?, "change\n");

        assert_eq!(receipt.author, LANDER);
        // Python stores the receipt with sorted keys and no spaces.
        assert_eq!(
            receipt.text,
            format!(
                "{{\"commit_sha\":\"{sha}\",\"facts\":{{\"activation_class\":\"none\",\
                 \"admission_basis\":\"request_snapshot\",\
                 \"admission_policy_revision\":\"policy-1\",\
                 \"admission_snapshot_revision\":\"snapshot-1\",\"branch\":\"trunk\",\
                 \"integration_base\":\"{}\",\"landed_by_session_id\":\"{LANDER}\",\
                 \"landed_tip\":\"{sha}\",\"mode\":\"ff\",\"observed_tip\":\"{sha}\",\
                 \"provenance\":\"recorded\"}},\"kind\":\"landing\"}}",
                world.base
            )
        );

        let content = format!(
            "Landed #{} \"{}\" {short} on trunk at {short}; activation none",
            task.seq,
            task.title,
            short = &sha[..10]
        );
        assert_eq!(
            *world.messages.stored.lock().unwrap(),
            [CREATOR, DELEGATOR].map(|to| (LANDER.to_owned(), to.to_owned(), content.clone()))
        );
        assert_eq!(
            *world.index.0.lock().unwrap(),
            [(
                world.repo.clone(),
                Uuid::parse_str(PROJECT)?,
                sha.clone(),
                BTreeSet::from(["synthetic/change.txt".to_owned()]),
            )]
        );
        // The tool's own names are set on top of the runner's environment, which still has PATH.
        assert_eq!(world.shim.take("targets")?, [sha.as_str()]);
        assert_eq!(
            world.shim.take("environment")?,
            [format!(
                "gobby-land candidate={sha} mode=ff class=none lander={LANDER}|1|C"
            )]
        );
        Ok(())
    })
}

/// The snapshot carries the landing event and every fact a `task_land` rule can read.
#[test]
fn admission_judges_the_landing_event_and_its_facts() -> Result<()> {
    with_world(async |world| {
        let sha = world.candidate(
            "lane",
            &[("docs/b.md", "b\n"), ("a.txt", "a\n")],
            &world.base,
        )?;
        let tip = world.direct(&[("docs/moved.md", "moved\n")])?;
        let task = world.task(&[&sha]).await?;
        world.judge(Judge::Block("Permission required."));
        let answer = world.land(&task, &sha).await?;
        assert_eq!(
            answer.to_string(),
            refused(&sha, "none", &[], &["Permission required."]).to_string()
        );
        assert_eq!(world.tip()?, tip);
        assert!(world.receipts(&task).await?.is_empty());
        {
            let snapshots = world.policy.snapshots.lock().unwrap();
            let [snapshot] = snapshots.as_slice() else {
                panic!("{} evaluations", snapshots.len());
            };
            assert_eq!(snapshot.event, "task_land");
            assert_eq!(snapshot.task["id"], json!(task.id));
            for (fact, expected) in [
                ("closure_intent", json!("landing")),
                ("candidate_commit_sha", json!(sha)),
                ("candidate_paths", json!(["a.txt", "docs/b.md"])),
                ("candidate_paths_available", json!(true)),
                ("integration_branch", json!("trunk")),
                ("integration_base", json!(tip)),
                ("candidate_contains_integration_base", json!(false)),
                ("integration_path_grant", json!(true)),
            ] {
                assert_eq!(snapshot.facts.get(fact), Some(&expected), "{fact}");
            }
        }

        // A later attempt is judged again.
        world.judge(Judge::Allow);
        assert_eq!(world.land(&task, &sha).await?["landed"], true);
        Ok(())
    })
}

#[test]
fn a_shared_path_escalates_the_task_and_releases_its_claim() -> Result<()> {
    with_world(async |world| {
        let sha = world.candidate("lane", &[("synthetic/change.txt", "lane\n")], &world.base)?;
        let tip = world.direct(&[("synthetic/change.txt", "moved\n")])?;
        let task = world.task(&[&sha]).await?;
        world
            .client
            .execute(
                "UPDATE session_variables SET variables = variables || $2
                 WHERE session_id = $1::text::uuid",
                &[
                    &LANDER,
                    &json!({"claimed_tasks": {task.id.as_str(): format!("#{}", task.seq)}}),
                ],
            )
            .await?;
        let expected = recorded(
            &contract!("tasks_mcp_land_commit_base_update_required"),
            &sha,
        );

        let answer = world.land(&task, &sha).await?;
        assert_eq!(answer.to_string(), expected.to_string());
        assert_eq!(world.tip()?, tip);
        assert_eq!(
            world.escalation(&task).await?,
            (
                true,
                Some(conflict_reason(
                    &sha,
                    "base_update_required",
                    "\"synthetic/change.txt\""
                )),
                None
            )
        );
        let claimed: Option<Value> = world
            .client
            .query_one(
                "SELECT variables->'claimed_tasks'->$2 FROM session_variables
                 WHERE session_id = $1::text::uuid",
                &[&LANDER, &task.id],
            )
            .await?
            .get(0);
        assert_eq!(claimed, None);

        // An escalated task stays escalated, and a repeat says so.
        let repeat = world.land(&task, &sha).await?;
        assert_eq!(repeat.to_string(), expected.to_string());

        // A closed task has no escalation route left.
        let closed = world.task(&[&sha]).await?;
        world
            .client
            .execute(
                "UPDATE tasks SET closed_at = now(), closed_reason = 'done'
                 WHERE id = $1::text::uuid",
                &[&closed.id],
            )
            .await?;
        let answer = world.land(&closed, &sha).await?;
        assert_eq!(
            answer.to_string(),
            refused(
                &sha,
                "none",
                &["synthetic/change.txt"],
                &["base_update_required"]
            )
            .to_string()
        );
        assert!(!world.escalation(&closed).await?.0);
        Ok(())
    })
}

/// Only a conflict on its own escalates: another blocker leaves the task alone.
#[test]
fn a_conflict_beside_another_blocker_does_not_escalate() -> Result<()> {
    with_world(async |world| {
        let sha = world.candidate("lane", &[("docs/shared.md", "lane\n")], &world.base)?;
        world.direct(&[("docs/shared.md", "moved\n")])?;
        let task = world.task(&[&sha]).await?;
        let shared = ["docs/shared.md"];
        let answer = world.land_as(PLAIN, &task, &sha).await?;
        let blockers = ["landing_authority_required", "base_update_required"];
        assert_eq!(answer, refused(&sha, "none", &shared, &blockers));
        world.freeze(None)?;
        let answer = world.land(&task, &sha).await?;
        let blockers = ["landing_frozen", "base_update_required"];
        assert_eq!(answer, refused(&sha, "none", &shared, &blockers));
        assert_eq!(
            world.escalation(&task).await?,
            (false, None, Some(LANDER.to_owned()))
        );
        Ok(())
    })
}

#[test]
fn a_merge_conflict_escalates_with_gits_own_report() -> Result<()> {
    with_world(async |world| {
        let sha = world.candidate("lane", &[("synthetic/conflict/in.txt", "x\n")], &world.base)?;
        let tip = world.direct(&[("synthetic/conflict", "file\n")])?;
        let task = world.task(&[&sha]).await?;
        let report = Command::new(GIT)
            .current_dir(&world.repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["merge-tree", "--write-tree", &tip, &sha])
            .output()?;
        let report = String::from_utf8(report.stdout)?;
        assert!(report.contains("CONFLICT (file/directory)"), "{report}");
        let mut expected = recorded(&contract!("tasks_mcp_land_commit_merge_conflict"), &sha);
        expected["message"] = json!(report);

        let answer = world.land(&task, &sha).await?;
        assert_eq!(answer.to_string(), expected.to_string());
        assert_eq!(world.tip()?, tip);
        assert_eq!(
            world.escalation(&task).await?,
            (
                true,
                Some(conflict_reason(&sha, "merge_conflict", "")),
                None
            )
        );
        Ok(())
    })
}

/// Paths the tip did not touch land as a merge of the tip and the candidate, around whatever
/// else is staged, modified or untracked in the checkout.
#[test]
fn a_moved_tip_with_disjoint_paths_lands_a_merge() -> Result<()> {
    with_world(async |world| {
        let sha = world.candidate("lane", &[("tests/test_lane.py", "lane = 1\n")], &world.base)?;
        let moved = world.direct(&[("docs/moved.md", "moved\n")])?;
        let task = world.task(&[&sha]).await?;
        world.write("docs/staged.md", "staged\n")?;
        world.git(&["add", "docs/staged.md"])?;
        world.write("README.md", "dirty\n")?;
        world.write("notes.txt", "untracked\n")?;

        let answer = world.land(&task, &sha).await?;
        let merge = world.tip()?;
        let receipt = world.receipt(&task).await?;
        let expected = json!({
            "landed": true,
            "commit_sha": sha,
            "branch": "trunk",
            "landed_tip": merge,
            "observed_tip": merge,
            "mode": "merge",
            "activation_class": "none",
            "provenance": "recorded",
            "merge_commit": merge,
            "admission_basis": "request_snapshot",
            "admission_policy_revision": "policy-1",
            "admission_snapshot_revision": "snapshot-1",
            "receipt_id": receipt.id,
            "already_landed": false,
            "landed_by_session_id": LANDER,
            "worktree_merged": false,
        });
        assert_eq!(answer.to_string(), expected.to_string());
        assert_eq!(receipt.body["facts"]["merge_commit"], json!(merge));
        assert_eq!(receipt.body["facts"]["integration_base"], json!(moved));
        assert_eq!(
            world.git(&["log", "-1", "--format=%P|%B", &merge])?,
            format!("{moved} {sha}|chore: land {} for #{}", &sha[..10], task.seq)
        );
        assert_eq!(
            world.git(&["diff", "--cached", "--name-only"])?,
            "docs/staged.md"
        );
        assert_eq!(world.read("README.md")?, "dirty\n");
        assert_eq!(world.read("notes.txt")?, "untracked\n");
        assert_eq!(world.read("tests/test_lane.py")?, "lane = 1\n");
        assert!(!world.escalation(&task).await?.0);

        // The replay hands back the same landing.
        let mut replayed = expected;
        replayed["already_landed"] = json!(true);
        let replay = world.land(&task, &sha).await?;
        assert_eq!(replay.to_string(), replayed.to_string());
        Ok(())
    })
}

/// Git could merge the file, but the reviewed file is not what would land.
#[test]
fn a_clean_merge_of_a_shared_path_still_needs_a_base_update() -> Result<()> {
    with_world(async |world| {
        let text = |first: &str, last: &str| {
            let middle: String = (0..20).map(|line| format!("line {line}\n")).collect();
            format!("{first}\n{middle}{last}\n")
        };
        let base = world.direct(&[("docs/shared.md", &text("first", "last"))])?;
        let sha = world.candidate("lane", &[("docs/shared.md", &text("lane", "last"))], &base)?;
        let tip = world.direct(&[("docs/shared.md", &text("first", "moved"))])?;
        world.git(&["merge-tree", "--write-tree", &tip, &sha])?;
        let answer = world.land(&world.task(&[&sha]).await?, &sha).await?;
        assert_eq!(answer["blockers"], json!(["base_update_required"]));
        assert_eq!(answer["shared_paths"], json!(["docs/shared.md"]));
        assert_eq!(world.tip()?, tip);
        assert_eq!(world.git(&["rev-parse", "lane"])?, sha);
        Ok(())
    })
}

/// The tip and the candidate each merged both sides, so they have two merge bases. Returns the
/// candidate, which adds only `docs/lane.md` to the tip.
fn criss_cross(world: &World) -> Result<String> {
    let left = world.candidate("left", &[("src/gobby/left.py", "left = 1\n")], &world.base)?;
    let right = world.candidate(
        "right",
        &[("src/gobby/right.py", "right = 1\n")],
        &world.base,
    )?;
    world.git(&["merge", "-q", "--ff-only", &left])?;
    world.git(&["merge", "-q", "--no-ff", &right, "-m", "tip merges right"])?;
    world.git(&["switch", "-q", "-c", "lane", &right])?;
    world.git(&["merge", "-q", "--no-ff", &left, "-m", "lane merges left"])?;
    let lane = world.git(&["rev-parse", "HEAD"])?;
    world.git(&["switch", "-q", "trunk"])?;
    let sha = world.candidate("docs-lane", &[("docs/lane.md", "lane\n")], &lane)?;
    let bases = world.git(&["merge-base", "--all", "trunk", &sha])?;
    ensure!(bases.lines().count() == 2, "two merge bases");
    Ok(sha)
}

#[test]
fn criss_cross_paths_equal_to_the_tip_are_not_shared() -> Result<()> {
    with_world(async |world| {
        let sha = criss_cross(&world)?;
        let answer = world.land(&world.task(&[&sha]).await?, &sha).await?;
        assert_eq!(answer["landed"], true, "{answer}");
        assert_eq!(answer["mode"], "merge");
        assert_eq!(answer["activation_class"], "none");
        assert_eq!(
            world.git(&["diff", "--name-only", "trunk^1", "trunk"])?,
            "docs/lane.md"
        );
        Ok(())
    })
}

#[test]
fn a_racing_tip_is_read_again_and_every_check_repeats() -> Result<()> {
    with_world(async |world| {
        let git = format!("{GIT} -C '{}'", world.repo.display());
        let race = |sha: &str| {
            [(
                "merge",
                1,
                When::Before,
                format!("{git} merge -q --ff-only {sha}"),
            )]
        };

        let absorbed = world.candidate("absorbed", &[("tests/a.py", "a = 1\n")], &world.base)?;
        let racer = world.candidate("racer", &[("docs/race.md", "race\n")], &world.base)?;
        world.shim.arm(&race(&racer))?;
        let answer = world
            .land(&world.task(&[&absorbed]).await?, &absorbed)
            .await?;
        assert_eq!(answer["landed"], true, "{answer}");
        assert_eq!(answer["mode"], "merge");
        assert_eq!(answer["admission_snapshot_revision"], "snapshot-2");
        let merge = world.tip()?;
        assert_eq!(
            world.git(&["log", "-1", "--format=%P", &merge])?,
            format!("{racer} {absorbed}")
        );
        assert_eq!(world.shim.take("targets")?, [absorbed, merge.clone()]);

        let shared = world.candidate("shared", &[("docs/shared.md", "lane\n")], &merge)?;
        let racer = world.candidate("shared-racer", &[("docs/shared.md", "race\n")], &merge)?;
        world.shim.arm(&race(&racer))?;
        let task = world.task(&[&shared]).await?;
        let answer = world.land(&task, &shared).await?;
        assert_eq!(answer["error"], "base_update_required", "{answer}");
        assert_eq!(answer["shared_paths"], json!(["docs/shared.md"]));
        assert_eq!(world.tip()?, racer);

        // A rewind past a restart-class ancestor moves the merge base, so the class changes too.
        let ancestor = world.direct(&[("src/gobby/feature.py", "x = 1\n")])?;
        let restart = world.candidate("restart", &[("docs/restart.md", "lane\n")], &ancestor)?;
        let rewound = world.candidate("rewound", &[("docs/rewound.md", "r\n")], &racer)?;
        world.shim.arm(&[(
            "merge",
            1,
            When::Before,
            format!("{git} reset -q --hard {rewound}"),
        )])?;
        let answer = world
            .land(&world.task(&[&restart]).await?, &restart)
            .await?;
        assert_eq!(answer["landed"], true, "{answer}");
        assert_eq!(answer["activation_class"], "restart");
        assert_eq!(answer["mode"], "merge");
        assert_eq!(
            world.git(&["log", "-1", "--format=%P", "trunk"])?,
            format!("{rewound} {restart}")
        );
        Ok(())
    })
}

#[test]
fn a_tip_that_moves_three_times_is_contention() -> Result<()> {
    with_world(async |world| {
        let sha = world.candidate("lane", &[("synthetic/change.txt", "lane\n")], &world.base)?;
        let task = world.task(&[&sha]).await?;
        let mut racers = vec![world.base.clone()];
        let mut scripts = Vec::new();
        for race in 1..=3 {
            let path = format!("docs/race-{race}.md");
            let racer = world.candidate(
                &format!("racer-{race}"),
                &[(&path, "r\n")],
                &racers[race - 1],
            )?;
            scripts.push((
                "merge",
                race,
                When::Before,
                format!(
                    "{GIT} -C '{}' merge -q --ff-only {racer}",
                    world.repo.display()
                ),
            ));
            racers.push(racer);
        }
        world.shim.arm(&scripts)?;
        let answer = world.land(&task, &sha).await?;
        assert_eq!(
            answer.to_string(),
            recorded(&contract!("tasks_mcp_land_commit_tip_contention"), &sha).to_string()
        );
        let targets = world.shim.take("targets")?;
        assert_eq!((targets.len(), targets[0].as_str()), (3, sha.as_str()));
        assert_eq!(world.tip()?, racers[3]);
        assert!(world.receipts(&task).await?.is_empty());
        Ok(())
    })
}

/// No refusal resets or cleans the shared checkout.
#[test]
fn a_dirty_or_busy_checkout_is_left_as_it_was() -> Result<()> {
    with_world(async |world| {
        let dirty = world.candidate("dirty", &[("README.md", "lane\n")], &world.base)?;
        let busy = world.candidate("busy", &[("docs/busy.md", "busy\n")], &world.base)?;
        world.write("docs/staged.md", "staged\n")?;
        world.git(&["add", "docs/staged.md"])?;
        world.write("notes.txt", "untracked\n")?;
        world.write("README.md", "dirty\n")?;
        let state = || -> Result<[String; 4]> {
            Ok([
                world.tip()?,
                world.git(&["ls-files", "--stage"])?,
                world.git(&["status", "--porcelain"])?,
                world.read("README.md")?,
            ])
        };
        let before = state()?;

        let answer = world.land(&world.task(&[&dirty]).await?, &dirty).await?;
        assert_eq!(answer["error"], "checkout_dirty", "{answer}");
        assert_eq!(answer["blockers"], json!(["checkout_dirty"]));
        let message = answer["message"].as_str().context("message")?;
        assert!(message.contains("would be overwritten"), "{message}");
        assert!(message.contains("README.md"), "{message}");
        assert_eq!(state()?, before);

        let lock = world.common().join("index.lock");
        fs::write(&lock, "")?;
        let answer = world.land(&world.task(&[&busy]).await?, &busy).await?;
        fs::remove_file(&lock)?;
        assert_eq!(answer["error"], "checkout_busy", "{answer}");
        let message = answer["message"].as_str().context("message")?;
        assert!(message.contains("index.lock"), "{message}");
        assert_eq!(state()?, before);
        Ok(())
    })
}

/// Git can move the ref and then fail, so the ref decides: a landed target is reported landed.
#[test]
fn a_ref_that_moved_before_git_failed_is_landed() -> Result<()> {
    with_world(async |world| {
        let first = world.candidate("first", &[("docs/first.md", "1\n")], &world.base)?;
        let second = world.candidate("second", &[("docs/second.md", "2\n")], &first)?;
        let ahead = world.candidate("ahead", &[("docs/ahead.md", "3\n")], &second)?;
        let idle = world.candidate("idle", &[("docs/idle.md", "4\n")], &ahead)?;
        world.write("README.md", "dirty\n")?;
        world.write("notes.txt", "untracked\n")?;
        let kill = || "kill -KILL $$".to_owned();

        world.shim.arm(&[("merge", 1, When::After, kill())])?;
        let answer = world.land(&world.task(&[&first]).await?, &first).await?;
        assert_eq!(answer["landed"], true, "{answer}");
        assert_eq!(answer["provenance"], "recorded");

        // Another writer moves on from the landed target, then Git dies.
        world.shim.arm(&[(
            "merge",
            1,
            When::After,
            format!(
                "{GIT} -C '{}' merge -q --ff-only {ahead}; {}",
                world.repo.display(),
                kill()
            ),
        )])?;
        let task = world.task(&[&second]).await?;
        let answer = world.land(&task, &second).await?;
        assert_eq!(answer["landed"], true, "{answer}");
        assert_eq!(answer["landed_tip"], json!(second));
        assert_eq!(answer["observed_tip"], json!(ahead));
        let facts = world.receipt(&task).await?.body["facts"].clone();
        assert_eq!(facts["landed_tip"], json!(second));
        assert_eq!(facts["observed_tip"], json!(ahead));

        // Git dies without moving the ref.
        world.shim.arm(&[("merge", 1, When::Before, kill())])?;
        let answer = world.land(&world.task(&[&idle]).await?, &idle).await?;
        let mut expected = refused(&idle, "none", &[], &["git_interrupted"]);
        expected["message"] = json!(" M README.md\n?? notes.txt\n");
        assert_eq!(answer.to_string(), expected.to_string());
        assert_eq!(world.tip()?, ahead);
        assert_eq!(world.read("README.md")?, "dirty\n");
        Ok(())
    })
}

#[test]
fn an_unstored_message_is_reported_and_the_landing_stands() -> Result<()> {
    with_world(async |world| {
        let sha = world.candidate("lane", &[("docs/lane.md", "x\n")], &world.base)?;
        let task = world.task(&[&sha]).await?;
        *world.messages.refused.lock().unwrap() = Some(CREATOR);
        let answer = world.land_as(OTHER, &task, &sha).await?;
        assert_eq!(answer["landed"], true, "{answer}");
        assert_eq!(answer["notification_pending"], json!([CREATOR]));
        assert_eq!(answer["worktree_merged"], false);
        // The claimant hears of a landing by someone else.
        let stored: Vec<String> = world
            .messages
            .stored
            .lock()
            .unwrap()
            .iter()
            .map(|(_, to, _)| to.clone())
            .collect();
        assert_eq!(stored, [LANDER, DELEGATOR]);
        assert_eq!(world.receipt(&task).await?.author, OTHER);
        Ok(())
    })
}

/// The strongest class among the landed paths, for a landing and for its message.
#[test]
fn landed_paths_name_their_activation_class() -> Result<()> {
    with_world(async |world| {
        let cases: [(&[&str], &str); 14] = [
            (&["docs/a.md"], "none"),
            (&["tests/a.py"], "none"),
            (&["web/src/a.ts"], "ui_build"),
            (&["web/src/b.ts", "docs/b.md"], "ui_build"),
            (&["src/gobby/a.py", "docs/line\nbreak.md"], "restart"),
            (&["pyproject.toml"], "restart"),
            (&[".gobby/workflows/rules/a.yaml"], "restart"),
            (&[".gobby/workflows/rules/nested/a.yaml"], "none"),
            (&[".gobby/workflows/agents/a.txt"], "none"),
            (
                &["src/gobby/install/shared/workflows/agents/a.yaml"],
                "reload",
            ),
            (
                &["src/gobby/install/shared/workflows/agents/a.yml"],
                "restart",
            ),
            (
                &[
                    "src/gobby/install/shared/workflows/agents/b.yaml",
                    "web/b.ts",
                ],
                "restart",
            ),
            (&["crates/a/src/lib.rs", "src/gobby/b.py"], "cutover"),
            (&["Cargo.lock"], "cutover"),
        ];
        for (lane, (paths, class)) in cases.into_iter().enumerate() {
            let files: Vec<(&str, &str)> = paths.iter().map(|path| (*path, "x\n")).collect();
            let sha = world.candidate(&format!("lane-{lane}"), &files, &world.tip()?)?;
            let answer = world.land(&world.task(&[&sha]).await?, &sha).await?;
            assert_eq!(answer["landed"], true, "{paths:?}: {answer}");
            assert_eq!(answer["activation_class"], class, "{paths:?}");
        }
        Ok(())
    })
}

#[test]
fn a_schema_change_needs_its_identity_carrier() -> Result<()> {
    with_world(async |world| {
        let pin = "src/gobby/storage/schema_expected_identity.json";
        for (lane, path) in [
            "crates/gcore/assets/schema/migrations/999_x.sql",
            "crates/gcore/assets/schema/baseline.sql",
            "crates/gcore/src/schema/assets.rs",
        ]
        .into_iter()
        .enumerate()
        {
            let base = world.tip()?;
            let bare = world.candidate(&format!("bare-{lane}"), &[(path, "x\n")], &base)?;
            let task = world.task(&[&bare]).await?;
            let mut expected = refused(&bare, "cutover", &[], &["schema_carriers_missing"]);
            expected["missing_schema_carriers"] = json!([pin]);
            let answer = world.land(&task, &bare).await?;
            assert_eq!(answer.to_string(), expected.to_string());
            assert!(!world.escalation(&task).await?.0);
            assert_eq!(world.tip()?, base);

            let identity = format!("{lane}\n");
            let files = [(path, "x\n"), (pin, identity.as_str())];
            let carried = world.candidate(&format!("carried-{lane}"), &files, &base)?;
            let answer = world
                .land(&world.task(&[&carried]).await?, &carried)
                .await?;
            assert_eq!(answer["landed"], true, "{answer}");
            assert_eq!(answer["activation_class"], "cutover");
        }
        Ok(())
    })
}

/// The landing goes to the main checkout's branch, whichever linked tree the hub names.
#[test]
fn the_landing_branch_is_the_main_checkouts() -> Result<()> {
    with_world(async |world| {
        let sha = world.candidate("lane", &[("docs/lane.md", "x\n")], &world.base)?;
        let task = world.task(&[&sha]).await?;

        // The main checkout changes branch while the candidate is judged.
        world.shim.arm(&[(
            "merge-tree",
            1,
            When::Before,
            format!("{GIT} -C '{}' switch -q -c different", world.repo.display()),
        )])?;
        let answer = world.land(&task, &sha).await?;
        let expected = refused(&sha, "none", &[], &["main_checkout_branch_changed"]);
        assert_eq!(answer.to_string(), expected.to_string());
        assert_eq!(world.tip()?, world.base);
        world.shim.disarm()?;
        world.git(&["switch", "-q", "trunk"])?;

        let linked = world.temp.0.join("linked");
        let path = linked.to_str().context("UTF-8")?;
        world.git(&["worktree", "add", "-q", path, "lane"])?;
        world.bind(&linked).await?;
        // From a linked tree, an ordinary change in the main checkout blocks.
        world.write("README.md", "dirty\n")?;
        let answer = world.land(&task, &sha).await?;
        let mut expected = refused(&sha, "none", &[], &["checkout_dirty"]);
        expected["message"] = json!(" M README.md\n");
        assert_eq!(answer.to_string(), expected.to_string());
        assert_eq!(world.tip()?, world.base);

        world.git(&["checkout", "-q", "--", "README.md"])?;
        let answer = world.land(&task, &sha).await?;
        assert_eq!(answer["landed"], true, "{answer}");
        assert_eq!(answer["branch"], "trunk");
        assert_eq!(world.tip()?, sha);
        assert_eq!(world.read("docs/lane.md")?, "x\n");
        Ok(())
    })
}

#[test]
fn a_landing_holds_the_landing_lock_until_it_is_done() -> Result<()> {
    with_world(async |world| {
        let sha = world.candidate("lane", &[("docs/lane.md", "x\n")], &world.base)?;
        let task = world.task(&[&sha]).await?;

        // Another holder keeps the landing from reading the tip.
        ensure!(world.lock().await?, "the landing lock is free");
        let waiting = async {
            let landing = world.land(&task, &sha);
            tokio::pin!(landing);
            let early = tokio::time::timeout(Duration::from_millis(500), &mut landing).await;
            assert!(early.is_err(), "landed without the lock: {early:?}");
            assert_eq!(world.tip()?, world.base);
            world.freeze(None)?;
            ensure!(world.unlock().await?, "the test held the lock");
            landing.await
        };
        let answer = tokio::time::timeout(Duration::from_secs(20), waiting).await??;
        // The freeze set under the lock is seen, and a refusal gives the lock back.
        assert_eq!(answer["blockers"], json!(["landing_frozen"]), "{answer}");
        assert!(world.lock().await? && world.unlock().await?);
        world.thaw()?;

        let answer = world
            .land_during(&task, &sha, ("merge", 1), async |world| {
                ensure!(!world.lock().await?, "the landing dropped its lock");
                Ok(())
            })
            .await?;
        assert_eq!(answer["landed"], true, "{answer}");
        assert!(world.lock().await? && world.unlock().await?);
        Ok(())
    })
}

/// Python bumps managed versions only on the branch `0.5.0`. The native landing has no bump, so
/// it refuses that branch before any ref moves.
#[test]
fn a_branch_that_needs_a_version_bump_is_refused() -> Result<()> {
    with_world(async |world| {
        let sha = world.candidate("lane", &[("docs/lane.md", "x\n")], &world.base)?;
        world.git(&["switch", "-q", "-c", "0.5.0"])?;
        let task = world.task(&[&sha]).await?;
        let answer = world.land(&task, &sha).await?;
        assert_eq!(answer["landed"], false, "{answer}");
        assert_eq!(
            answer["blockers"],
            json!(["binary_version_generation_failed"])
        );
        assert_eq!(answer["error"], "binary_version_generation_failed");
        assert_eq!(world.git(&["rev-parse", "0.5.0"])?, world.base);
        assert_eq!(world.shim.take("targets")?, [""; 0]);
        assert!(world.receipts(&task).await?.is_empty());

        // A managed crate changes on any other branch without a bump.
        world.git(&["switch", "-q", "trunk"])?;
        let manifest = "[package]\nname = \"gobby-code\"\nversion = \"1.0.0\"\n";
        let files = [
            ("crates/gcode/Cargo.toml", manifest),
            ("crates/gcode/src/main.rs", "fn main() {}\n"),
        ];
        let managed = world.candidate("managed", &files, &world.base)?;
        let answer = world
            .land(&world.task(&[&managed]).await?, &managed)
            .await?;
        assert_eq!(answer["landed_tip"], json!(managed), "{answer}");
        assert_eq!(world.read("crates/gcode/Cargo.toml")?, manifest);
        Ok(())
    })
}
