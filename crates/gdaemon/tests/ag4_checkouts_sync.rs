//! Replay the recorded checkout sync rows against real Git checkouts in a temporary root.
//!
//! The fixture repeats the recorder's Git topology with its pinned identity and date, so the
//! recorded commit ids reproduce exactly. Every case gets a fresh fixture because sync moves Git.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request};
use gobby_agents::CheckoutsFamily;
use gobby_agents::effects::MachineEffects;
use gobby_core::admission::{Admission, Caller};
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use tempfile::TempDir;
use uuid::Uuid;

#[cfg(unix)]
#[path = "ag4_checkouts_sync/merge_clone.rs"]
mod merge_clone;
#[cfg(unix)]
#[path = "ag4_checkouts_sync/merge_clone_lock.rs"]
mod merge_clone_lock;

pub(crate) const PROJECT: Uuid = uuid::uuid!("b4481904-7270-4b2d-af72-4b5ce8bf119a");
pub(crate) const MACHINE: Uuid = uuid::uuid!("87a74ce1-9d33-469a-b5dc-22b0a940e11f");
const OWNER: Uuid = uuid::uuid!("326fbe4c-eacf-4b4d-b3d0-cac0bdf60ab2");
pub(crate) const WORKTREE: Uuid = uuid::uuid!("14cde9ed-4cea-47d0-a25e-88885193de13");
const CLONE: Uuid = uuid::uuid!("996f5aec-3241-4fb5-9093-4bae1e91885d");
const REMOTE: Uuid = uuid::uuid!("5e3a1c4d-0b6f-4f0e-9a51-2d7c8e9f0a1b");
const FOREIGN: Uuid = uuid::uuid!("7b2e4d6f-8a1c-4e3b-9d5f-0c2a4e6b8d1f");
const SESSION: Uuid = uuid::uuid!("aafdb44d-3b57-4685-94e5-9b2f91529e90");
const SEEDED_AT: &str = "2020-01-02T03:04:05+00:00";
const GIT_DATE: &str = "2026-01-02T03:04:05+00:00";
const PROJECT_HOME: &str = "synthetic-launch-project";
pub(crate) const BASE: &str = "edfec7f859e31764b26adba1c5e8e917620b0a94";
const ADVANCED: &str = "bca2921252db424450b77d702845f7c8046c9cec";
const REFERENCE: &str =
    include_str!("../../../tests/contracts/checkouts_remote/cases/reference.json");

/// Git as the recorder ran it: no global or system config, file protocol only, pinned
/// identity and date.
pub(crate) fn git(directory: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .current_dir(directory)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ALLOW_PROTOCOL", "file")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .env("GIT_AUTHOR_NAME", "Synthetic Checkout")
        .env("GIT_AUTHOR_EMAIL", "checkout@example.test")
        .env("GIT_AUTHOR_DATE", GIT_DATE)
        .env("GIT_COMMITTER_NAME", "Synthetic Checkout")
        .env("GIT_COMMITTER_EMAIL", "checkout@example.test")
        .env("GIT_COMMITTER_DATE", GIT_DATE)
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "fixture git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Base {
    /// Checkouts at the first commit, as every non-default recorded case leaves them.
    Unchanged,
    /// The recorder's sync setup: `main` and the clone's remote branch advance one commit.
    Advanced,
    /// Advanced, and the worktree holds its own edit of the same line.
    Diverged,
    /// The recorder's merge and push setup: `main` stays at the first commit and the
    /// worktree commits its own edit.
    WorktreeAhead,
}

pub(crate) struct Fixture {
    family: CheckoutsFamily,
    pub(crate) context: FamilyContext,
    pub(crate) pool: Arc<Pool>,
    pub(crate) root: PathBuf,
    pub(crate) worktree: PathBuf,
    clone: PathBuf,
    _temp: TempDir,
    pub(crate) _database: RunDatabase,
}

impl Fixture {
    fn prepare(base: Base) -> Result<Self> {
        let database =
            crate::fixture_database::ready_database().context("isolated checkout sync hub")?;
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let home = root.join("gobby");
        let repo = root.join("checkout");
        let bare = root.join("remote.git");
        let worktree = home
            .join("worktrees")
            .join(PROJECT_HOME)
            .join("existing-worktree");
        let clone = home
            .join("clones")
            .join(PROJECT_HOME)
            .join("existing-clone");
        std::fs::create_dir_all(&home)?;
        std::fs::write(home.join("machine_id"), MACHINE.to_string())?;
        std::fs::create_dir(&repo)?;
        let bare_text = bare.to_str().context("bare path")?;
        let remote = format!("file://{bare_text}");
        let worktree_text = worktree.to_str().context("worktree path")?;
        let clone_text = clone.to_str().context("clone path")?;

        git(&repo, &["init", "--initial-branch=main"])?;
        git(
            &root,
            &["init", "--bare", "--initial-branch=main", bare_text],
        )?;
        // Merge and rebase run under the daemon's environment, which carries no fixture
        // identity, so each checkout names one in its own config.
        git(&repo, &["config", "user.name", "Synthetic Checkout"])?;
        git(&repo, &["config", "user.email", "checkout@example.test"])?;
        std::fs::write(repo.join("tracked.txt"), b"synthetic checkout\n")?;
        git(&repo, &["add", "tracked.txt"])?;
        git(&repo, &["commit", "-m", "Synthetic base"])?;
        git(&repo, &["remote", "add", "origin", &remote])?;
        git(&repo, &["push", "--set-upstream", "origin", "main"])?;

        std::fs::create_dir_all(worktree.parent().context("worktree parent")?)?;
        std::fs::create_dir_all(clone.parent().context("clone parent")?)?;
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "existing-worktree",
                worktree_text,
                "main",
            ],
        )?;
        git(&repo, &["push", "origin", "main:refs/heads/existing-clone"])?;
        git(
            &repo,
            &["clone", "--branch", "existing-clone", &remote, clone_text],
        )?;
        git(&clone, &["config", "user.name", "Synthetic Checkout"])?;
        git(&clone, &["config", "user.email", "checkout@example.test"])?;
        if matches!(base, Base::Advanced | Base::Diverged) {
            std::fs::write(repo.join("tracked.txt"), b"updated base\n")?;
            git(&repo, &["commit", "-am", "Advance synthetic base"])?;
            git(
                &repo,
                &["push", "origin", "main", "main:refs/heads/existing-clone"],
            )?;
        }
        if matches!(base, Base::Diverged | Base::WorktreeAhead) {
            std::fs::write(worktree.join("tracked.txt"), b"worktree edit\n")?;
            git(&worktree, &["commit", "-am", "Synthetic worktree change"])?;
        }

        let repo_text = repo.to_str().context("repo path")?;
        let mut db = connect_readwrite_without_grant(database.url())?;
        db.execute("INSERT INTO users(id, email, name, password_hash) VALUES ($1, 'checkout@example.invalid', 'Checkout fixture', 'fixture')", &[&OWNER])?;
        db.execute(
            "INSERT INTO machines(id, hostname, owner_user_id) VALUES ($1, 'checkout-fixture', $2)",
            &[&MACHINE, &OWNER],
        )?;
        db.execute(
            "INSERT INTO projects(id, name) VALUES ($1, $2)",
            &[&PROJECT, &PROJECT_HOME],
        )?;
        db.execute(
            "INSERT INTO project_checkouts(machine_id, project_id, root_path) VALUES ($1, $2, $3)",
            &[&MACHINE, &PROJECT, &repo_text],
        )?;
        db.execute(
            "INSERT INTO worktrees(id, project_id, machine_id, branch_name, worktree_path, base_branch, created_at, updated_at, last_activity_at) VALUES ($1, $2, $3, 'existing-worktree', $4, 'main', $5::text::timestamptz, $5::text::timestamptz, $5::text::timestamptz)",
            &[&WORKTREE, &PROJECT, &MACHINE, &worktree_text, &SEEDED_AT],
        )?;
        db.execute(
            "INSERT INTO clones(id, project_id, machine_id, branch_name, clone_path, base_branch, remote_url, created_at, updated_at) VALUES ($1, $2, $3, 'existing-clone', $4, 'main', $5, $6::text::timestamptz, $6::text::timestamptz)",
            &[&CLONE, &PROJECT, &MACHINE, &clone_text, &remote, &SEEDED_AT],
        )?;
        drop(db);
        let pool = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-ag4-sync-fixture".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?);
        let context = context(&pool, home);
        Ok(Self {
            family: CheckoutsFamily::new(),
            context,
            pool,
            root,
            worktree,
            clone,
            _temp: temp,
            _database: database,
        })
    }

    pub(crate) async fn open(base: Base) -> Result<Self> {
        let fixture = tokio::task::spawn_blocking(move || Self::prepare(base)).await??;
        <CheckoutsFamily as RouteFamily<()>>::start(&fixture.family, &fixture.context)
            .await
            .map_err(|err| anyhow::anyhow!("checkout family start: {err:?}"))?;
        Ok(fixture)
    }

    pub(crate) fn materialize(&self, value: &Value) -> Result<Value> {
        let root = self.root.to_str().context("fixture root")?;
        let mut text = value.to_string().replace("<case>", root);
        for (marker, id) in [
            ("@project@", PROJECT),
            ("@local-machine@", MACHINE),
            ("@worktree@", WORKTREE),
            ("@clone@", CLONE),
        ] {
            text = text.replace(marker, &id.to_string());
        }
        Ok(serde_json::from_str(&text)?)
    }

    /// The two checkout rows with times as `<datetime>`, and which time columns left the
    /// seeded value.
    pub(crate) async fn rows(&self) -> Result<(Value, Value)> {
        let conn = self.pool.get().await?;
        let row = conn
            .query_one(
                "SELECT jsonb_build_object(
                   'worktrees', (SELECT jsonb_agg(to_jsonb(w)) FROM worktrees w),
                   'clones', (SELECT jsonb_agg(to_jsonb(c)) FROM clones c)),
                 jsonb_build_object(
                   'worktree', (SELECT jsonb_build_object(
                      'created_at', created_at <> $1::text::timestamptz,
                      'updated_at', updated_at <> $1::text::timestamptz,
                      'last_activity_at', last_activity_at <> $1::text::timestamptz)
                    FROM worktrees WHERE id = $2),
                   'clone', (SELECT jsonb_build_object(
                      'created_at', created_at <> $1::text::timestamptz,
                      'updated_at', updated_at <> $1::text::timestamptz,
                      'last_sync_at', last_sync_at IS NOT NULL)
                    FROM clones WHERE id = $3))",
                &[&SEEDED_AT, &WORKTREE, &CLONE],
            )
            .await?;
        let mut rows: Value = row.try_get(0)?;
        for table in ["worktrees", "clones"] {
            for row in rows[table].as_array_mut().into_iter().flatten() {
                for field in [
                    "created_at",
                    "updated_at",
                    "last_activity_at",
                    "last_sync_at",
                ] {
                    if row.get(field).is_some_and(|time| !time.is_null()) {
                        row[field] = json!("<datetime>");
                    }
                }
            }
        }
        Ok((rows, row.try_get(1)?))
    }

    /// The recorder's Git view of each repository, keyed as the recording keys it.
    pub(crate) fn git_state(&self) -> Result<Value> {
        let mut state = serde_json::Map::new();
        for (key, path) in [
            ("source".to_owned(), self.root.join("checkout")),
            (self.relative(&self.worktree)?, self.worktree.clone()),
            (self.relative(&self.clone)?, self.clone.clone()),
        ] {
            state.insert(key, repository_state(&path)?);
        }
        let bare = git(
            &self.root.join("remote.git"),
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )?;
        state.insert("bare_refs".into(), json!(bare.lines().collect::<Vec<_>>()));
        Ok(Value::Object(state))
    }

    fn relative(&self, path: &Path) -> Result<String> {
        Ok(path
            .strip_prefix(&self.root)?
            .to_str()
            .context("relative checkout path")?
            .to_owned())
    }

    pub(crate) async fn mcp(
        &self,
        caller: &Caller,
        server: &str,
        tool: &str,
        arguments: &Value,
    ) -> Value {
        let result =
            gobby_agents::mcp::call(&self.context, PROJECT, caller, server, tool, arguments)
                .await
                .unwrap_or_else(|err| gobby_core::domain_error::mcp::error_result(&err));
        json!({ "result": result })
    }

    /// Whether the family claims the route, and its answer to an admitted request.
    async fn http(&self, caller: Caller, path: &str) -> Result<Value> {
        let (parts, ()) = Request::builder()
            .method(Method::POST)
            .uri(path)
            .body(())?
            .into_parts();
        let claimed = <CheckoutsFamily as RouteFamily<()>>::claims(&self.family, &parts);
        let mut request = Request::builder()
            .method(Method::POST)
            .uri(path)
            .body(Body::empty())?;
        request.extensions_mut().insert(Admission::Admitted(caller));
        let response = match <CheckoutsFamily as RouteFamily<()>>::serve_claim(
            &self.family,
            &(),
            ([127, 0, 0, 1], 4100).into(),
            request,
        )
        .await
        {
            Err(response) => response,
            Ok(_) => return Ok(json!({"claimed": claimed, "status": "passed through"})),
        };
        let status = response.status().as_u16();
        let body = to_bytes(response.into_body(), 64 * 1024).await?;
        let body = if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body)?
        };
        Ok(json!({ "claimed": claimed, "status": status, "body": body }))
    }
}

fn context(pool: &Arc<Pool>, home: PathBuf) -> FamilyContext {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let effects: Arc<dyn MachineEffects> = Arc::new(
        gobby_daemon::agent_effects::AgentEffects::new(home.clone(), None, Arc::clone(pool)),
    );
    let mut extensions = Extensions::new();
    extensions.insert(effects);
    FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::clone(pool)),
        config,
        home,
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    })
}

fn repository_state(path: &Path) -> Result<Value> {
    let head = git(path, &["rev-parse", "HEAD"])?;
    let head_ref = git(path, &["symbolic-ref", "-q", "HEAD"])?;
    let refs: serde_json::Map<String, Value> =
        git(path, &["for-each-ref", "--format=%(refname) %(objectname)"])?
            .lines()
            .filter_map(|line| line.split_once(' '))
            .map(|(name, sha)| (name.to_owned(), json!(sha)))
            .collect();
    let lines = |args: &[&str]| -> Result<Vec<String>> {
        Ok(git(path, args)?.lines().map(str::to_owned).collect())
    };
    let tracked = std::fs::read(path.join("tracked.txt"))?;
    Ok(json!({
        "head": {"ref": head_ref.trim(), "sha": head.trim()},
        "refs": refs,
        "status": lines(&["status", "--porcelain=v1", "--untracked-files=all"])?,
        "unmerged": lines(&["ls-files", "-u"])?,
        "files": {"tracked.txt": sha256_hex(&tracked)},
    }))
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The recorded Git state reduced to the keys `repository_state` reads.
pub(crate) fn recorded_git(state: &Value) -> Value {
    let mut reduced = serde_json::Map::new();
    for (key, repository) in state.as_object().into_iter().flatten() {
        let value = if key == "bare_refs" {
            repository.clone()
        } else {
            json!({
                "head": repository["head"],
                "refs": repository["refs"],
                "status": repository["status"],
                "unmerged": repository["unmerged"],
                "files": repository["files"],
            })
        };
        reduced.insert(key.clone(), value);
    }
    Value::Object(reduced)
}

/// Whether Git holds an unfinished merge or rebase in the checkout.
fn operation_in_progress(checkout: &Path) -> Result<bool> {
    let git_dir = git(checkout, &["rev-parse", "--absolute-git-dir"])?;
    let git_dir = Path::new(git_dir.trim());
    Ok(["MERGE_HEAD", "rebase-merge", "rebase-apply"]
        .iter()
        .any(|marker| git_dir.join(marker).exists()))
}

pub(crate) fn api_key() -> Caller {
    Caller::ApiKey {
        user_id: OWNER.to_string(),
        machine_id: MACHINE.to_string(),
        key_id: Uuid::nil().to_string(),
    }
}

fn admitted_caller(name: &str) -> Option<Caller> {
    match name {
        "api_key" => Some(api_key()),
        "break_glass" => Some(Caller::BreakGlass),
        "ordinary_cookie" => Some(Caller::Browser {
            user_id: OWNER.to_string(),
        }),
        // Front-door refusals: the admission suite replays them per row.
        _ => None,
    }
}

/// Which seeded time columns a case moves: a successful clone sync records the sync, a
/// successful MCP worktree sync touches the row, and nothing else moves a time.
fn moved(identity: &str, variant: &str) -> Value {
    let still_worktree =
        json!({"created_at": false, "updated_at": false, "last_activity_at": false});
    let still_clone = json!({"created_at": false, "updated_at": false, "last_sync_at": false});
    if variant != "default" {
        return json!({"worktree": still_worktree, "clone": still_clone});
    }
    if identity.contains("clone") {
        return json!({
            "worktree": still_worktree,
            "clone": {"created_at": false, "updated_at": true, "last_sync_at": true},
        });
    }
    if identity.starts_with("MCP ") {
        return json!({
            "worktree": {"created_at": false, "updated_at": true, "last_activity_at": true},
            "clone": still_clone,
        });
    }
    json!({"worktree": still_worktree, "clone": still_clone})
}

/// Project live worktree rows onto the frozen Python recordings' schema.
/// Native fixtures continue to inspect the fork and landing target fields directly.
pub(crate) fn python_recorded_checkout_rows(mut snapshot: Value) -> Value {
    for worktree in snapshot["worktrees"].as_array_mut().into_iter().flatten() {
        if let Some(row) = worktree.as_object_mut() {
            row.remove("base_commit_sha");
            row.remove("cleanup_target_branch");
        }
    }
    snapshot
}

async fn replay(shard: &str) -> Result<()> {
    let shard: Value = serde_json::from_str(shard)?;
    let identity = shard["identity"].as_str().context("checkout identity")?;
    let cases = shard["cases"].as_array().context("checkout cases")?;
    let mut failures = Vec::new();
    let mut count = 0;
    for case in cases {
        let variant = case["variant"].as_str().context("variant")?;
        let caller_name = case["caller"].as_str();
        let caller = match caller_name {
            Some(name) => match admitted_caller(name) {
                Some(caller) => caller,
                None => continue,
            },
            None => api_key(),
        };
        let base = if variant == "default" {
            Base::Advanced
        } else {
            Base::Unchanged
        };
        let fixture = Fixture::open(base).await?;
        let label = format!("{identity} {variant} {}", caller_name.unwrap_or("mcp"));
        let git_before = tokio::task::block_in_place(|| fixture.git_state())?;
        if base == Base::Advanced {
            assert_eq!(
                git_before,
                recorded_git(&case["git"]["before"]),
                "{label}: fixture Git does not match the recorded starting state"
            );
        }
        let (rows_before, _) = fixture.rows().await?;
        assert_eq!(
            python_recorded_checkout_rows(rows_before),
            fixture.materialize(&json!({
                "worktrees": case["db"]["before"]["worktrees"],
                "clones": case["db"]["before"]["clones"],
            }))?,
            "{label}: fixture rows do not match the recorded starting rows"
        );

        let actual = if let Some(path) = identity.strip_prefix("HTTP POST ") {
            let path = path
                .replace("{worktree_id}", &WORKTREE.to_string())
                .replace("{clone_id}", &CLONE.to_string());
            let mut answer = fixture.http(caller, &path).await?;
            if answer["claimed"] != true {
                failures.push(format!(
                    "{label}: the checkout family does not claim POST {path}"
                ));
            }
            json!({"status": answer["status"].take(), "body": answer["body"].take()})
        } else {
            let (server, tool) = identity
                .strip_prefix("MCP ")
                .and_then(|entry| entry.split_once(':'))
                .context("MCP checkout identity")?;
            let arguments = fixture.materialize(&case["arguments"])?;
            fixture.mcp(&caller, server, tool, &arguments).await
        };
        count += 1;
        let expected = fixture.materialize(&case["envelope"])?;
        if actual != expected {
            failures.push(format!("{label}: expected {expected}, got {actual}"));
        }

        let git_after = tokio::task::block_in_place(|| fixture.git_state())?;
        let expected_git = if base == Base::Advanced {
            recorded_git(&case["git"]["after"])
        } else {
            git_before
        };
        if git_after != expected_git {
            failures.push(format!(
                "{label}: Git expected {expected_git}, got {git_after}"
            ));
        }
        let (rows_after, moved_after) = fixture.rows().await?;
        let rows_after = python_recorded_checkout_rows(rows_after);
        let expected_rows = fixture.materialize(&json!({
            "worktrees": case["db"]["after"]["worktrees"],
            "clones": case["db"]["after"]["clones"],
        }))?;
        if rows_after != expected_rows {
            failures.push(format!(
                "{label}: rows expected {expected_rows}, got {rows_after}"
            ));
        }
        let expected_moved = moved(identity, variant);
        if moved_after != expected_moved {
            failures.push(format!(
                "{label}: moved times expected {expected_moved}, got {moved_after}"
            ));
        }
    }
    assert!(count > 0, "{identity}: fixture must contain replayed cases");
    assert!(
        failures.is_empty(),
        "{identity}: recorded checkout sync differs:\n{}",
        failures.join("\n")
    );
    Ok(())
}

macro_rules! recorded_sync {
    ($test:ident, $shard:literal) => {
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn $test() -> Result<()> {
            replay(include_str!(concat!(
                "../../../tests/fixtures/port/ag4-checkouts/cases/",
                $shard,
                ".json"
            )))
            .await
        }
    };
}

recorded_sync!(mcp_sync_worktree, "mcp-gobby-worktrees-sync-worktree");
recorded_sync!(mcp_sync_clone, "mcp-gobby-clones-sync-clone");
recorded_sync!(
    http_sync_worktree,
    "http-post-api-source-control-worktrees-worktree-id-sync"
);
recorded_sync!(
    http_sync_clone,
    "http-post-api-source-control-clones-clone-id-sync"
);

/// A merge that conflicts returns Git's report as the error, aborts, and leaves the checkout
/// and its row where they were.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_sync_worktree_conflict_aborts_and_keeps_checkout() -> Result<()> {
    let fixture = Fixture::open(Base::Diverged).await?;
    let before = tokio::task::block_in_place(|| fixture.git_state())?;
    let (rows_before, _) = fixture.rows().await?;
    let answer = fixture
        .mcp(
            &api_key(),
            "gobby-worktrees",
            "sync_worktree",
            &json!({"worktree_id": WORKTREE.to_string()}),
        )
        .await;
    assert_eq!(answer["result"]["success"], false, "{answer}");
    let error = answer["result"]["error"].as_str().context("sync error")?;
    assert!(
        error.contains("CONFLICT (content): Merge conflict in tracked.txt"),
        "a conflicted sync returns Git's merge report: {answer}"
    );
    assert_eq!(
        answer["result"].as_object().map(serde_json::Map::len),
        Some(2),
        "a failed sync returns only success and error: {answer}"
    );
    assert!(!tokio::task::block_in_place(|| operation_in_progress(
        &fixture.worktree
    ))?);
    assert_eq!(tokio::task::block_in_place(|| fixture.git_state())?, before);
    let (rows_after, moved_after) = fixture.rows().await?;
    assert_eq!(rows_after, rows_before);
    assert_eq!(
        moved_after,
        moved("MCP gobby-worktrees:sync_worktree", "conflict")
    );
    Ok(())
}

/// The HTTP row rebases; a conflict is a 409 carrying the sync response with the abort noted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_sync_worktree_conflict_aborts_and_keeps_checkout() -> Result<()> {
    let fixture = Fixture::open(Base::Diverged).await?;
    let before = tokio::task::block_in_place(|| fixture.git_state())?;
    let (rows_before, _) = fixture.rows().await?;
    let answer = fixture
        .http(
            api_key(),
            &format!("/api/source-control/worktrees/{WORKTREE}/sync"),
        )
        .await?;
    assert_eq!(
        answer,
        json!({
            "claimed": true,
            "status": 409,
            "body": {"detail": {
                "success": false,
                "message": "Sync failed due to conflicts; aborted",
                "id": WORKTREE.to_string(),
                "source_branch": "main",
            }},
        })
    );
    assert!(!tokio::task::block_in_place(|| operation_in_progress(
        &fixture.worktree
    ))?);
    assert_eq!(tokio::task::block_in_place(|| fixture.git_state())?, before);
    let (rows_after, _) = fixture.rows().await?;
    assert_eq!(rows_after, rows_before);
    Ok(())
}

/// Source branches Git would read as an option, a forced refspec or a revision expression.
const HOSTILE_SOURCES: &[&str] = &[
    "--exec=touch injected",
    "origin/--upload-pack=touch injected",
    "origin/+main:refs/heads/existing-clone",
    "+main",
    "main..existing-clone",
    "main@{1}",
];

/// Caller text never reaches Git as an option or refspec: each hostile source is refused
/// before any Git runs, on both rows, and moves nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sync_worktree_refuses_hostile_source_branch() -> Result<()> {
    let fixture = Fixture::open(Base::Advanced).await?;
    let before = tokio::task::block_in_place(|| fixture.git_state())?;
    let (rows_before, _) = fixture.rows().await?;
    for source in HOSTILE_SOURCES {
        let refusal = format!("Invalid source branch '{source}'");
        let answer = fixture
            .mcp(
                &api_key(),
                "gobby-worktrees",
                "sync_worktree",
                &json!({"worktree_id": WORKTREE.to_string(), "source_branch": source}),
            )
            .await;
        assert_eq!(
            answer,
            json!({"result": {"success": false, "error": refusal}})
        );
        let query: String = form_urlencoded::Serializer::new(String::new())
            .append_pair("source_branch", source)
            .finish();
        let answer = fixture
            .http(
                api_key(),
                &format!("/api/source-control/worktrees/{WORKTREE}/sync?{query}"),
            )
            .await?;
        assert_eq!(
            answer,
            json!({
                "claimed": true,
                "status": 409,
                "body": {"detail": {
                    "success": false,
                    "message": refusal,
                    "id": WORKTREE.to_string(),
                    "source_branch": source,
                }},
            })
        );
    }
    for directory in [&fixture.root, &fixture.worktree] {
        assert!(!directory.join("injected").exists(), "no command ran");
    }
    assert_eq!(tokio::task::block_in_place(|| fixture.git_state())?, before);
    let (rows_after, _) = fixture.rows().await?;
    assert_eq!(rows_after, rows_before);
    Ok(())
}

async fn clone_status(fixture: &Fixture) -> Result<String> {
    Ok(fixture
        .pool
        .get()
        .await?
        .query_one("SELECT status FROM clones WHERE id=$1", &[&CLONE])
        .await?
        .get(0))
}

async fn set_clone_status(fixture: &Fixture, status: &str) -> Result<()> {
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE clones SET status=$2 WHERE id=$1",
            &[&CLONE, &status],
        )
        .await?;
    Ok(())
}

async fn sync_clone(fixture: &Fixture) -> Value {
    fixture
        .mcp(
            &api_key(),
            "gobby-clones",
            "sync_clone",
            &json!({"clone_id": CLONE.to_string()}),
        )
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_lease_refuses_worktree_activity() -> Result<()> {
    use crate::ag4_checkouts_fence::{arm, rotate};
    let fixture = Fixture::open(Base::Advanced).await?;
    let owner = arm(&fixture._database, &fixture.pool).await?;
    rotate(&owner).await?;
    let reply = fixture
        .mcp(
            &api_key(),
            "gobby-worktrees",
            "sync_worktree",
            &json!({"worktree_id": WORKTREE}),
        )
        .await;
    assert_eq!(
        fixture.rows().await?.1["worktree"]["last_activity_at"],
        false,
        "{reply}"
    );
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_lease_refuses_rebound_clone_sync() -> Result<()> {
    use crate::ag4_checkouts_fence::{arm, rebind};
    let fixture = Fixture::open(Base::Advanced).await?;
    let before = fixture.rows().await?;
    let owner = arm(&fixture._database, &fixture.pool).await?;
    let capture = fixture.pool.capture_fence();
    rebind(&owner, &fixture.pool).await?;
    let reply = capture.clone().scope(sync_clone(&fixture)).await;
    assert_eq!(fixture.rows().await?, before, "{reply}");
    assert_eq!(reply["result"]["isError"], true);
    assert!(capture.refused());
    assert_eq!(sync_clone(&fixture).await, synced());
    assert_eq!(fixture.rows().await?.1["clone"]["last_sync_at"], true);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_lease_refuses_revoked_clone_sync() -> Result<()> {
    let fixture = Fixture::open(Base::Advanced).await?;
    let before = fixture.rows().await?;
    let _owner = crate::ag4_checkouts_fence::arm(&fixture._database, &fixture.pool).await?;
    fixture.pool.revoke_fence();
    let reply = sync_clone(&fixture).await;
    assert_eq!(fixture.rows().await?, before, "{reply}");
    assert_eq!(reply["result"]["isError"], true);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_lease_refuses_clone_reservation() -> Result<()> {
    use crate::ag4_checkouts_fence::{arm, rotate};
    let fixture = Fixture::open(Base::Advanced).await?;
    let before = fixture.rows().await?;
    let owner = arm(&fixture._database, &fixture.pool).await?;
    rotate(&owner).await?;
    let reply = sync_clone(&fixture).await;
    assert_eq!(fixture.rows().await?, before, "{reply}");
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    Ok(())
}

#[cfg(unix)]
async fn rotate_during_fetch(fail: bool) -> Result<()> {
    use crate::ag4_checkouts_fence::{Release, arm, rotate};
    let fixture = Arc::new(Fixture::open(Base::Advanced).await?);
    hold_clone_fetch(&fixture)?;
    if fail {
        let script = fixture.root.join("wait-pack.sh");
        let content = std::fs::read_to_string(&script)?;
        std::fs::write(&script, content.replace("exec git upload-pack", "exit 1 #"))?;
    }
    let owner = arm(&fixture._database, &fixture.pool).await?;
    let _release = Release(fixture.root.join("release"));
    let first = spawn_sync(&fixture);
    wait_for_fetch(&fixture).await?;
    assert_eq!(clone_status(&fixture).await?, "syncing");
    rotate(&owner).await?;
    release_fetch(&fixture)?;
    let reply = first.await?;
    assert_eq!(clone_status(&fixture).await?, "syncing", "{reply}");
    assert_eq!(fixture.rows().await?.1["clone"]["last_sync_at"], false);
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_lease_refuses_replaced_syncing_reservation() -> Result<()> {
    let fixture = Arc::new(Fixture::open(Base::Advanced).await?);
    hold_clone_fetch(&fixture)?;
    let _release = crate::ag4_checkouts_fence::Release(fixture.root.join("release"));
    let first = spawn_sync(&fixture);
    wait_for_fetch(&fixture).await?;
    set_clone_status(&fixture, "syncing").await?;
    release_fetch(&fixture)?;
    let reply = first.await?;
    assert_eq!(clone_status(&fixture).await?, "syncing", "{reply}");
    assert_eq!(fixture.rows().await?.1["clone"]["last_sync_at"], false);
    assert_eq!(reply["result"]["error_code"], "clone_sync_unsettled");
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_lease_refuses_clone_settlement() -> Result<()> {
    rotate_during_fetch(false).await
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_lease_refuses_clone_restore() -> Result<()> {
    rotate_during_fetch(true).await
}

#[cfg(unix)]
fn spawn_sync(fixture: &Arc<Fixture>) -> tokio::task::JoinHandle<Value> {
    let fixture = Arc::clone(fixture);
    tokio::spawn(async move { sync_clone(&fixture).await })
}

#[cfg(unix)]
fn sync_in_progress() -> Value {
    json!({"result": {"success": false, "id": CLONE.to_string(), "error_code": "clone_sync_in_progress"}})
}

#[cfg(unix)]
fn synced() -> Value {
    json!({"result": {"message": format!("Synced clone {CLONE} (pull)")}})
}

/// Make the clone's fetches wait: Git runs the clone's own upload-pack command, which marks
/// `started` and serves only once `release` exists.
#[cfg(unix)]
fn hold_clone_fetch(fixture: &Fixture) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let root = fixture.root.to_str().context("fixture root")?;
    let script = fixture.root.join("wait-pack.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\ntouch '{root}/started'\nwhile [ ! -e '{root}/release' ]; do sleep 0.05; done\nexec git upload-pack \"$@\"\n"
        ),
    )?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    git(
        &fixture.clone,
        &[
            "config",
            "remote.origin.uploadpack",
            script.to_str().context("script path")?,
        ],
    )?;
    Ok(())
}

#[cfg(unix)]
async fn wait_for_fetch(fixture: &Fixture) -> Result<()> {
    let started = fixture.root.join("started");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !started.exists() {
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "the clone's fetch never started"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

#[cfg(unix)]
fn release_fetch(fixture: &Fixture) -> Result<()> {
    Ok(std::fs::write(fixture.root.join("release"), b"")?)
}

/// A clone being deleted is refused, runs no Git and stays `deleting`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sync_clone_refuses_a_deleting_row() -> Result<()> {
    let fixture = Fixture::open(Base::Advanced).await?;
    let before = tokio::task::block_in_place(|| fixture.git_state())?;
    set_clone_status(&fixture, "deleting").await?;
    assert_eq!(
        sync_clone(&fixture).await,
        json!({"result": {"success": false, "id": CLONE.to_string(), "error_code": "worktree_removal_in_progress"}})
    );
    assert_eq!(clone_status(&fixture).await?, "deleting");
    assert_eq!(tokio::task::block_in_place(|| fixture.git_state())?, before);
    Ok(())
}

/// A `syncing` mark that no sync holds belongs to a sync that never finished: the next sync
/// takes the clone over, pulls, and hands it back `active`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sync_clone_takes_over_an_unheld_mark() -> Result<()> {
    let fixture = Fixture::open(Base::Advanced).await?;
    set_clone_status(&fixture, "syncing").await?;
    assert_eq!(
        sync_clone(&fixture).await,
        json!({"result": {"message": format!("Synced clone {CLONE} (pull)")}})
    );
    assert_eq!(clone_status(&fixture).await?, "active");
    Ok(())
}

/// One sync holds a clone at a time: a second sync while the first runs Git is refused and
/// the row stays `syncing`. No pool connection is held across Git: both of the pool's two
/// connections answer while it runs.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sync_clone_refuses_a_second_sync_while_git_runs() -> Result<()> {
    let fixture = Arc::new(Fixture::open(Base::Advanced).await?);
    hold_clone_fetch(&fixture)?;
    let first = spawn_sync(&fixture);
    wait_for_fetch(&fixture).await?;
    assert_eq!(sync_clone(&fixture).await, sync_in_progress());
    assert_eq!(clone_status(&fixture).await?, "syncing");
    let both = (fixture.pool.get().await?, fixture.pool.get().await?);
    for conn in [&both.0, &both.1] {
        conn.query_one("SELECT 1", &[]).await?;
    }
    drop(both);
    release_fetch(&fixture)?;
    assert_eq!(first.await?, synced());
    assert_eq!(clone_status(&fixture).await?, "active");
    Ok(())
}

/// A request dropped while its sync runs Git leaves the sync running: the clone stays held
/// until Git ends, then is handed back `active` and released, and the next sync succeeds.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sync_clone_cancelled_during_git_releases_the_clone_when_git_ends() -> Result<()> {
    let fixture = Arc::new(Fixture::open(Base::Advanced).await?);
    hold_clone_fetch(&fixture)?;
    let first = spawn_sync(&fixture);
    wait_for_fetch(&fixture).await?;
    first.abort();
    assert!(first.await.is_err_and(|error| error.is_cancelled()));
    assert_eq!(sync_clone(&fixture).await, sync_in_progress());
    release_fetch(&fixture)?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let next = loop {
        let result = sync_clone(&fixture).await;
        if result != sync_in_progress() || tokio::time::Instant::now() >= deadline {
            break result;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(next, synced());
    assert_eq!(clone_status(&fixture).await?, "active");
    Ok(())
}

/// Any other writer of the clone's status during Git wins: the sync records nothing, answers
/// `clone_sync_unsettled`, and the row keeps the other writer's status.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sync_clone_yields_to_a_status_written_during_git() -> Result<()> {
    for status in ["deleting", "stale", "merged"] {
        let fixture = Arc::new(Fixture::open(Base::Advanced).await?);
        hold_clone_fetch(&fixture)?;
        let first = spawn_sync(&fixture);
        wait_for_fetch(&fixture).await?;
        set_clone_status(&fixture, status).await?;
        release_fetch(&fixture)?;
        assert_eq!(
            first.await?,
            json!({"result": {
                "success": false,
                "id": CLONE.to_string(),
                "error_code": "clone_sync_unsettled",
                "error": format!("Clone {CLONE} left 'syncing' during the sync; its result was not recorded"),
            }}),
            "{status}"
        );
        assert_eq!(clone_status(&fixture).await?, status);
        assert_eq!(
            fixture.rows().await?.1["clone"]["last_sync_at"],
            false,
            "{status}"
        );
    }
    Ok(())
}

/// The fixture must reproduce the recorded commit ids, or every SHA comparison is moot.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fixture_reproduces_recorded_commits() -> Result<()> {
    let fixture = Fixture::open(Base::Advanced).await?;
    let state = tokio::task::block_in_place(|| fixture.git_state())?;
    assert_eq!(state["source"]["head"]["sha"], ADVANCED);
    assert_eq!(
        state[fixture.relative(&fixture.worktree)?]["head"]["sha"],
        BASE
    );
    assert_eq!(
        state[fixture.relative(&fixture.clone)?]["head"]["sha"],
        BASE
    );
    Ok(())
}

struct RemoteFixture {
    context: FamilyContext,
    pool: Arc<Pool>,
    _temp: TempDir,
    _database: RunDatabase,
}

impl RemoteFixture {
    /// The remote reference world: the caller's user owns the hub machine and a remote
    /// machine holding every seeded row; a foreign user owns neither.
    fn prepare(seed: &Value) -> Result<(Self, Vec<(String, String)>)> {
        let database =
            crate::fixture_database::ready_database().context("isolated checkout sync hub")?;
        let temp = tempfile::tempdir()?;
        let home = temp.path().canonicalize()?;
        std::fs::write(home.join("machine_id"), MACHINE.to_string())?;
        let mut db = connect_readwrite_without_grant(database.url())?;
        for (user, email) in [
            (OWNER, "checkout@example.invalid"),
            (FOREIGN, "foreign@example.invalid"),
        ] {
            db.execute(
                "INSERT INTO users(id, email, name, password_hash) VALUES ($1, $2, 'Checkout fixture', 'fixture')",
                &[&user, &email],
            )?;
        }
        for (machine, host) in [(MACHINE, "checkout-hub"), (REMOTE, "checkout-remote")] {
            db.execute(
                "INSERT INTO machines(id, hostname, owner_user_id) VALUES ($1, $2, $3)",
                &[&machine, &host, &OWNER],
            )?;
        }
        db.execute(
            "INSERT INTO projects(id, name) VALUES ($1, $2)",
            &[&PROJECT, &PROJECT_HOME],
        )?;
        db.execute(
            "INSERT INTO sessions(id, external_id, machine_id, source, project_id, status) VALUES ($1, 'checkout-fixture', $2, 'test', $3, 'active')",
            &[&SESSION, &MACHINE, &PROJECT],
        )?;
        // Ids, paths and branches as the recorded world seeds them: one ordinal across kinds.
        let mut ids = Vec::new();
        let mut ordinal = 0;
        for (kind, prefix, table, column) in [
            (
                "worktree",
                "d0d00000-0000-4000-8000-",
                "worktrees",
                "worktree_path",
            ),
            ("clone", "c0c00000-0000-4000-8000-", "clones", "clone_path"),
        ] {
            for name in seed[table]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(name, _)| name)
            {
                ordinal += 1;
                let id: Uuid = format!("{prefix}{ordinal:012}").parse()?;
                let path = format!("/node-only/{REMOTE}/{table}/{name}");
                db.execute(
                    &format!("INSERT INTO {table}(id, project_id, machine_id, branch_name, {column}, base_branch, status, created_at, updated_at) VALUES ($1, $2, $3, $4, $5, 'main', 'active', $6::text::timestamptz, $6::text::timestamptz)"),
                    &[&id, &PROJECT, &REMOTE, &format!("synthetic/{name}"), &path, &SEEDED_AT],
                )?;
                ids.push((format!("@{kind}:{name}@"), id.to_string()));
            }
        }
        drop(db);
        let pool = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-ag4-sync-remote-fixture".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?);
        let context = context(&pool, home);
        Ok((
            Self {
                context,
                pool,
                _temp: temp,
                _database: database,
            },
            ids,
        ))
    }

    async fn rows(&self) -> Result<Value> {
        let conn = self.pool.get().await?;
        Ok(conn
            .query_one(
                "SELECT jsonb_build_object(
                   'worktrees', COALESCE((SELECT jsonb_agg(to_jsonb(w) ORDER BY id) FROM worktrees w), '[]'),
                   'clones', COALESCE((SELECT jsonb_agg(to_jsonb(c) ORDER BY id) FROM clones c), '[]'),
                   'sessions', COALESCE((SELECT jsonb_agg(to_jsonb(s) ORDER BY id) FROM sessions s), '[]'))",
                &[],
            )
            .await?
            .try_get(0)?)
    }
}

/// The observed rows cut to the columns the recorded rows name; a row-count difference keeps
/// the whole table so the comparison fails visibly.
fn project_rows(observed: &Value, recorded: &Value) -> Value {
    let mut projected = serde_json::Map::new();
    for table in ["worktrees", "clones", "sessions"] {
        let observed_rows = observed[table].as_array().map_or(&[][..], Vec::as_slice);
        let recorded_rows = recorded[table].as_array().map_or(&[][..], Vec::as_slice);
        let value = if observed_rows.len() == recorded_rows.len() {
            observed_rows
                .iter()
                .zip(recorded_rows)
                .map(|(row, shape)| {
                    shape
                        .as_object()
                        .into_iter()
                        .flatten()
                        .map(|(key, _)| (key.clone(), row[key].clone()))
                        .collect::<serde_json::Map<_, _>>()
                })
                .collect::<Vec<_>>()
                .into()
        } else {
            observed[table].clone()
        };
        projected.insert(table.into(), value);
    }
    Value::Object(projected)
}

async fn replay_reference(id: &str) -> Result<()> {
    let corpus: Value = serde_json::from_str(REFERENCE)?;
    let case = corpus["cases"]
        .as_array()
        .context("reference cases")?
        .iter()
        .find(|case| case["id"] == id)
        .context("reference case")?
        .clone();
    let seed = case["input"]["seed"].clone();
    let (fixture, ids) =
        tokio::task::spawn_blocking(move || RemoteFixture::prepare(&seed)).await??;
    // `@uuid:1@` stands for the literal id the case passes.
    let literal = case["input"]["args"]
        .as_object()
        .and_then(|args| args.values().next())
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let mut text = case.to_string();
    for (marker, value) in ids.into_iter().chain([
        ("@remote-machine@".into(), REMOTE.to_string()),
        ("@local-machine@".into(), MACHINE.to_string()),
        ("@project@".into(), PROJECT.to_string()),
        ("@parent@".into(), SESSION.to_string()),
        ("@uuid:1@".into(), literal),
    ]) {
        text = text.replace(&marker, &value);
    }
    let case: Value = serde_json::from_str(&text)?;
    let tool = case["input"]["tool"].as_str().context("reference tool")?;
    let server = if tool == "sync_clone" {
        "gobby-clones"
    } else {
        "gobby-worktrees"
    };
    let caller = if case["input"]["caller"] == "foreign" {
        Caller::ApiKey {
            user_id: FOREIGN.to_string(),
            machine_id: MACHINE.to_string(),
            key_id: Uuid::nil().to_string(),
        }
    } else {
        api_key()
    };
    let before = fixture.rows().await?;
    let result = gobby_agents::mcp::call(
        &fixture.context,
        PROJECT,
        &caller,
        server,
        tool,
        &case["input"]["args"],
    )
    .await
    .unwrap_or_else(|err| gobby_core::domain_error::mcp::error_result(&err));
    assert_eq!(result, case["expect"]["result"], "{id}: result");
    let after = fixture.rows().await?;
    assert_eq!(after, before, "{id}: a refused sync must leave every row");
    assert_eq!(
        project_rows(&after, &case["expect"]["rows"]),
        case["expect"]["rows"],
        "{id}: rows"
    );
    Ok(())
}

macro_rules! reference_sync {
    ($test:ident, $id:literal) => {
        #[tokio::test]
        async fn $test() -> Result<()> {
            replay_reference($id).await
        }
    };
}

reference_sync!(reference_sync_worktree_owned, "ref-sync-worktree-owned");
reference_sync!(reference_sync_worktree_foreign, "ref-sync-worktree-foreign");
reference_sync!(reference_sync_worktree_unknown, "ref-sync-worktree-unknown");
reference_sync!(
    reference_sync_worktree_ambiguous,
    "ref-sync-worktree-ambiguous"
);
reference_sync!(reference_sync_clone_owned, "ref-sync-clone-owned");
reference_sync!(reference_sync_clone_foreign, "ref-sync-clone-foreign");
reference_sync!(reference_sync_clone_unknown, "ref-sync-clone-unknown");
