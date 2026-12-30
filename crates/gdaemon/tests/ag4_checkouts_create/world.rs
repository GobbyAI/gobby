//! The recorded create world: the recorder's Git topology and rows, a recording
//! `CreateEffects`, and the MCP and HTTP entry points the create tests call.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request};
use gobby_agents::CheckoutsFamily;
use gobby_agents::checkout_tools::families;
use gobby_agents::effects::{CreateEffects, IsolationMetadata};
use gobby_agents::mcp::{VerifiedCurrentSession, call_with_session};
use gobby_core::admission::{Admission, Caller};
use gobby_core::domain_error::DomainError;
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::mcp::{ToolContext, ToolError, ToolRegistry};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_daemon::checkout_create_effects::CheckoutCreateEffects;
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use tempfile::TempDir;
use uuid::Uuid;

pub(super) const PROJECT: Uuid = uuid::uuid!("b4481904-7270-4b2d-af72-4b5ce8bf119a");
pub(super) const MACHINE: Uuid = uuid::uuid!("87a74ce1-9d33-469a-b5dc-22b0a940e11f");
pub(super) const OWNER: Uuid = uuid::uuid!("326fbe4c-eacf-4b4d-b3d0-cac0bdf60ab2");
pub(super) const STRANGER: Uuid = uuid::uuid!("7b2e4d6f-8a1c-4e3b-9d5f-0c2a4e6b8d1f");
pub(super) const WORKTREE: Uuid = uuid::uuid!("14cde9ed-4cea-47d0-a25e-88885193de13");
pub(super) const CLONE: Uuid = uuid::uuid!("996f5aec-3241-4fb5-9093-4bae1e91885d");
pub(super) const TASK: Uuid = uuid::uuid!("cb5f02a3-ff0a-475c-b502-35b96f945a5e");
/// The recorder's MCP caller session.
pub(super) const PARENT: Uuid = uuid::uuid!("aafdb44d-3b57-4685-94e5-9b2f91529e90");
/// A session that is the child of the agent run `RUN` when a test starts one.
pub(super) const CHILD: Uuid = uuid::uuid!("aafdb44d-3b57-4685-94e5-9b2f91529e91");
pub(super) const RUN: Uuid = uuid::uuid!("aafdb44d-3b57-4685-94e5-9b2f91529e92");
const SEEDED_AT: &str = "2020-01-02T03:04:05+00:00";
const GIT_DATE: &str = "2026-01-02T03:04:05+00:00";
pub(super) const PROJECT_HOME: &str = "synthetic-launch-project";
/// The recorder's first commit, where `main` stays.
pub(super) const BASE: &str = "edfec7f859e31764b26adba1c5e8e917620b0a94";
/// The recorder's `caller` branch tip, the source checkout's HEAD.
pub(super) const CALLER_TIP: &str = "86a3018ea58fa7f9cf5441c42baba8a7e5464835";

/// Git as the recorder ran it: no global or system config, file protocol only, pinned
/// identity and date.
pub(super) fn git(directory: &Path, args: &[&str]) -> Result<String> {
    let output = git_output(directory, args)?;
    anyhow::ensure!(
        output.status.success(),
        "fixture git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}

/// Git's standard output, or `None` when it exits non-zero.
pub(super) fn git_try(directory: &Path, args: &[&str]) -> Result<Option<String>> {
    let output = git_output(directory, args)?;
    Ok(output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned()))
}

fn git_output(directory: &Path, args: &[&str]) -> Result<std::process::Output> {
    Ok(Command::new("git")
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
        .output()?)
}

/// What a recording effect answers.
#[derive(Clone, Copy, Debug)]
pub(super) enum Effect {
    Ok,
    Fail(&'static str),
    /// Commit in the new checkout, moving its branch tip, then fail.
    CommitThenFail(&'static str),
}

impl Effect {
    fn apply(self, checkout: &Path) -> Result<(), String> {
        match self {
            Self::Ok => Ok(()),
            Self::Fail(error) => Err(error.into()),
            Self::CommitThenFail(error) => {
                let moved = (|| -> Result<()> {
                    std::fs::write(checkout.join("moved.txt"), b"moved after the fork\n")?;
                    git(checkout, &["add", "moved.txt"])?;
                    git(checkout, &["commit", "-m", "Move the fork"])?;
                    Ok(())
                })();
                moved.map_err(|err| format!("fixture commit failed: {err}"))?;
                Err(error.into())
            }
        }
    }
}

/// One call the create made into its effects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Call {
    Marker {
        project: Uuid,
        source: PathBuf,
        checkout: PathBuf,
        base_commit: String,
    },
    Pin {
        checkout: PathBuf,
    },
}

/// A `CreateEffects` that records each call and answers as configured.
pub(super) struct Recorder {
    at_marker: Mutex<Option<MarkerChange>>,
    at_pin: Mutex<Option<Arc<PinPause>>>,
    calls: Mutex<Vec<Call>>,
    marker: Effect,
    pin: Effect,
}

#[derive(Default)]
pub(super) struct PinPause {
    pub entered: tokio::sync::Notify,
    pub resume: tokio::sync::Notify,
}

pub(super) enum MarkerChange {
    Rotate(tokio_postgres::Client),
    Replace(Arc<Pool>),
    RequireSourceUnlocked,
}

impl CreateEffects for Recorder {
    fn isolation_marker(
        &self,
        project: Uuid,
        source_root: &Path,
        checkout: &Path,
        base_commit: &str,
        _metadata: IsolationMetadata,
    ) -> BoxFut<'_, Result<(), String>> {
        self.calls
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .push(Call::Marker {
                project,
                source: source_root.to_path_buf(),
                checkout: checkout.to_path_buf(),
                base_commit: base_commit.to_owned(),
            });
        let result = self.marker.apply(checkout);
        let change = self.at_marker.lock().unwrap().take();
        let source = source_root.to_path_buf();
        Box::pin(async move {
            match change {
                Some(MarkerChange::Rotate(owner)) => crate::ag4_checkouts_fence::rotate(&owner)
                    .await
                    .expect("rotate after insert"),
                Some(MarkerChange::Replace(pool)) => {
                    let conn = pool.get().await.unwrap();
                    let changed = conn
                        .execute(
                            "UPDATE worktrees SET status='abandoned' WHERE branch_name='seat'",
                            &[],
                        )
                        .await
                        .unwrap();
                    assert_eq!(changed, 1);
                }
                Some(MarkerChange::RequireSourceUnlocked) => {
                    tokio::task::spawn_blocking(move || {
                        use gobby_core::project_metadata;

                        project_metadata::lock(&source, std::time::Duration::ZERO)
                            .map(drop)
                            .map_err(|error| format!("source metadata lock: {error:?}"))
                    })
                    .await
                    .expect("source metadata lock probe")?;
                }
                None => {}
            }
            result
        })
    }

    fn pin(&self, checkout: &Path) -> BoxFut<'_, Result<(), String>> {
        self.calls
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .push(Call::Pin {
                checkout: checkout.to_path_buf(),
            });
        let result = self.pin.apply(checkout);
        let pause = self.at_pin.lock().unwrap().take();
        Box::pin(async move {
            if let Some(pause) = pause {
                pause.entered.notify_one();
                pause.resume.notified().await;
            }
            result
        })
    }
}

/// How a fixture is built.
#[derive(Clone, Copy)]
pub(super) struct Setup {
    /// Install a `CreateEffects`; without one a create is unavailable.
    pub effects: bool,
    /// Install the production `CheckoutCreateEffects` instead of the recording one.
    pub native: bool,
    pub marker: Effect,
    pub pin: Effect,
    /// The user who owns this machine.
    pub machine_owner: Uuid,
    /// Seed another machine's checkout of the project first: a distinct repository at
    /// `<case>/foreign` with its own commits.
    pub foreign_checkout: bool,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            effects: true,
            native: false,
            marker: Effect::Ok,
            pin: Effect::Ok,
            machine_owner: OWNER,
            foreign_checkout: false,
        }
    }
}

/// The machine holding the foreign checkout.
pub(super) const FOREIGN_MACHINE: Uuid = uuid::uuid!("87a74ce1-9d33-469a-b5dc-22b0a940e120");

pub(super) struct Fixture {
    pub family: CheckoutsFamily,
    pub context: FamilyContext,
    pub pool: Arc<Pool>,
    /// The case root, `<case>` in the recording.
    pub root: PathBuf,
    /// The Gobby home, `<case>/gobby`.
    pub home: PathBuf,
    /// The project's source checkout, `<case>/checkout`.
    pub repo: PathBuf,
    pub existing_worktree: PathBuf,
    recorder: Option<Arc<Recorder>>,
    _temp: TempDir,
    pub(super) _database: RunDatabase,
}

impl Fixture {
    fn prepare(setup: Setup) -> Result<Self> {
        let database =
            crate::fixture_database::ready_database().context("isolated checkout create hub")?;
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

        // `init_git` of the recorder.
        git(&repo, &["init", "--initial-branch=main"])?;
        git(
            &root,
            &["init", "--bare", "--initial-branch=main", bare_text],
        )?;
        std::fs::write(repo.join(".git/info/exclude"), b".gobby/\n")?;
        std::fs::write(repo.join("tracked.txt"), b"synthetic checkout\n")?;
        git(&repo, &["add", "tracked.txt"])?;
        git(&repo, &["commit", "-m", "Synthetic base"])?;
        git(&repo, &["remote", "add", "origin", &remote])?;
        git(&repo, &["push", "--set-upstream", "origin", "main"])?;
        // `seed_checkouts` of the recorder, with its create setup.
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
        git(&repo, &["switch", "-c", "caller"])?;
        std::fs::write(repo.join("tracked.txt"), b"caller base\n")?;
        git(&repo, &["commit", "-am", "Advance caller branch"])?;
        std::fs::create_dir(repo.join(".gobby"))?;
        std::fs::write(
            repo.join(".gobby/project.json"),
            json!({"id": PROJECT, "name": PROJECT_HOME}).to_string(),
        )?;

        let repo_text = repo.to_str().context("repo path")?;
        let mut db = connect_readwrite_without_grant(database.url())?;
        for (user, email) in [
            (OWNER, "checkout@example.invalid"),
            (STRANGER, "stranger@example.invalid"),
        ] {
            db.execute(
                "INSERT INTO users(id, email, name, password_hash) VALUES ($1, $2, 'Checkout fixture', 'fixture')",
                &[&user, &email],
            )?;
        }
        db.execute(
            "INSERT INTO machines(id, hostname, owner_user_id) VALUES ($1, 'checkout-fixture', $2)",
            &[&MACHINE, &setup.machine_owner],
        )?;
        db.execute(
            "INSERT INTO projects(id, name) VALUES ($1, $2)",
            &[&PROJECT, &PROJECT_HOME],
        )?;
        if setup.foreign_checkout {
            let foreign = root.join("foreign");
            std::fs::create_dir(&foreign)?;
            git(&foreign, &["init", "--initial-branch=main"])?;
            std::fs::write(foreign.join("tracked.txt"), b"foreign checkout\n")?;
            git(&foreign, &["add", "tracked.txt"])?;
            git(&foreign, &["commit", "-m", "Foreign base"])?;
            git(&foreign, &["switch", "-c", "caller"])?;
            std::fs::write(foreign.join("tracked.txt"), b"foreign caller\n")?;
            git(&foreign, &["commit", "-am", "Foreign caller"])?;
            db.execute(
                "INSERT INTO machines(id, hostname, owner_user_id) VALUES ($1, 'checkout-foreign', $2)",
                &[&FOREIGN_MACHINE, &OWNER],
            )?;
            // Inserted before this machine's row, so a first-row read would pick it.
            db.execute(
                "INSERT INTO project_checkouts(machine_id, project_id, root_path) VALUES ($1, $2, $3)",
                &[
                    &FOREIGN_MACHINE,
                    &PROJECT,
                    &foreign.to_str().context("foreign path")?,
                ],
            )?;
        }
        db.execute(
            "INSERT INTO project_checkouts(machine_id, project_id, root_path) VALUES ($1, $2, $3)",
            &[&MACHINE, &PROJECT, &repo_text],
        )?;
        for (session, external) in [
            (PARENT, "synthetic-parent-thread"),
            (CHILD, "synthetic-child"),
        ] {
            db.execute(
                "INSERT INTO sessions(id, external_id, machine_id, source, project_id, status) VALUES ($1, $2, $3, 'claude', $4, 'active')",
                &[&session, &external, &MACHINE, &PROJECT],
            )?;
        }
        db.execute(
            "INSERT INTO tasks(id, project_id, title, validation_criteria) VALUES ($1, $2, 'Checkout create fixture', 'Create a worktree')",
            &[&TASK, &PROJECT],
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
                application_name: "gobby-gdaemon-ag4-create-fixture".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?);
        let mut extensions = Extensions::new();
        if setup.effects && setup.native {
            let effects: Arc<dyn CreateEffects> =
                Arc::new(CheckoutCreateEffects::new(home.clone(), Arc::clone(&pool)));
            extensions.insert(effects);
        }
        let recorder = (setup.effects && !setup.native).then(|| {
            Arc::new(Recorder {
                at_marker: Mutex::new(None),
                at_pin: Mutex::new(None),
                calls: Mutex::new(Vec::new()),
                marker: setup.marker,
                pin: setup.pin,
            })
        });
        if let Some(recorder) = &recorder {
            // Keyed by the trait object type the handlers look up.
            let effects: Arc<dyn CreateEffects> = recorder.clone();
            extensions.insert(effects);
        }
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let context = FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::clone(&pool)),
            config,
            home: home.clone(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        });
        Ok(Self {
            family: CheckoutsFamily::new(),
            context,
            pool,
            root,
            home,
            repo,
            existing_worktree: worktree,
            recorder,
            _temp: temp,
            _database: database,
        })
    }

    pub async fn open(setup: Setup) -> Result<Self> {
        let fixture = tokio::task::spawn_blocking(move || Self::prepare(setup)).await??;
        <CheckoutsFamily as RouteFamily<()>>::start(&fixture.family, &fixture.context)
            .await
            .map_err(|err| anyhow::anyhow!("checkout family start: {err:?}"))?;
        Ok(fixture)
    }

    pub async fn open_default() -> Result<Self> {
        Self::open(Setup::default()).await
    }

    pub fn change_at_marker(&self, change: MarkerChange) {
        *self.recorder.as_ref().unwrap().at_marker.lock().unwrap() = Some(change);
    }

    pub fn pause_at_pin(&self) -> Arc<PinPause> {
        let pause = Arc::new(PinPause::default());
        *self.recorder.as_ref().unwrap().at_pin.lock().unwrap() = Some(Arc::clone(&pause));
        pause
    }

    /// The managed root, `<home>/worktrees`.
    pub fn managed_root(&self) -> PathBuf {
        self.home.join("worktrees")
    }

    /// The default path of a branch's checkout: `<root>/<repo dir>/<branch dir>`.
    pub fn default_path(&self, branch_dir: &str) -> PathBuf {
        self.managed_root().join("checkout").join(branch_dir)
    }

    pub fn calls(&self) -> Vec<Call> {
        self.recorder
            .as_ref()
            .map(|recorder| {
                recorder
                    .calls
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .clone()
            })
            .unwrap_or_default()
    }

    /// The created row's id: any worktree row other than the seeded one.
    pub async fn created_id(&self) -> Result<Option<Uuid>> {
        let conn = self.pool.get().await?;
        Ok(conn
            .query_opt(
                "SELECT id FROM worktrees WHERE id <> $1 ORDER BY worktree_path LIMIT 1",
                &[&WORKTREE],
            )
            .await?
            .map(|row| row.get(0)))
    }

    pub fn materialize(&self, value: &Value, created: Option<Uuid>) -> Result<Value> {
        let root = self.root.to_str().context("fixture root")?;
        let mut text = value.to_string().replace("<case>", root);
        for (marker, id) in [
            ("@project@", PROJECT),
            ("@local-machine@", MACHINE),
            ("@worktree@", WORKTREE),
            ("@clone@", CLONE),
            ("@task:checkout@", TASK),
            ("@parent@", PARENT),
        ] {
            text = text.replace(marker, &id.to_string());
        }
        if let Some(created) = created {
            text = text.replace("@uuid:1@", &created.to_string());
        }
        Ok(serde_json::from_str(&text)?)
    }

    /// The checkout rows ordered as the recorder orders them, with set times as
    /// `<datetime>`, and every task artifact.
    pub async fn rows(&self) -> Result<Value> {
        let conn = self.pool.get().await?;
        let row = conn
            .query_one(
                "SELECT jsonb_build_object(
                   'worktrees', COALESCE((SELECT jsonb_agg(to_jsonb(w) ORDER BY w.worktree_path) FROM worktrees w), '[]'),
                   'clones', COALESCE((SELECT jsonb_agg(to_jsonb(c) ORDER BY c.clone_path) FROM clones c), '[]'),
                   'artifacts', COALESCE((SELECT jsonb_agg(to_jsonb(a)) FROM task_artifacts a), '[]'))",
                &[],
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
        Ok(rows)
    }

    /// The recorder's Git view: the source, every checkout under the managed worktree and
    /// clone roots, and the bare remote's refs.
    pub fn git_state(&self) -> Result<Value> {
        let mut state = serde_json::Map::new();
        state.insert("source".into(), repository_state(&self.repo, &self.root)?);
        for kind in ["worktrees", "clones"] {
            let Ok(projects) = std::fs::read_dir(self.home.join(kind)) else {
                continue;
            };
            let mut found = Vec::new();
            for project in projects {
                let project = project?.path();
                if !project.is_dir() {
                    continue;
                }
                for checkout in std::fs::read_dir(&project)? {
                    let checkout = checkout?.path();
                    if checkout.is_dir() && checkout.join(".git").exists() {
                        found.push(checkout);
                    }
                }
            }
            found.sort();
            for checkout in found {
                let key = checkout
                    .strip_prefix(&self.root)
                    .unwrap_or(&checkout)
                    .to_str()
                    .context("checkout key")?
                    .to_owned();
                state.insert(key, repository_state(&checkout, &self.root)?);
            }
        }
        let bare = git(
            &self.root.join("remote.git"),
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )?;
        state.insert("bare_refs".into(), json!(bare.lines().collect::<Vec<_>>()));
        Ok(Value::Object(state))
    }

    /// The Git state and rows, to compare before and after a refused call.
    pub async fn snapshot(&self) -> Result<(Value, Value)> {
        let git = tokio::task::block_in_place(|| self.git_state())?;
        Ok((git, self.rows().await?))
    }

    /// The tip of a local branch in the source, or `None`.
    pub fn branch_tip(&self, branch: &str) -> Result<Option<String>> {
        Ok(git_try(
            &self.repo,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}^{{commit}}"),
            ],
        )?
        .map(|sha| sha.trim().to_owned()))
    }

    /// Whether a ref exists in the source.
    pub fn has_ref(&self, name: &str) -> Result<bool> {
        Ok(git_try(&self.repo, &["show-ref", "--verify", "--quiet", name])?.is_some())
    }

    /// Push `caller` to the remote as `remote-only` and forget its remote-tracking ref, so
    /// only a fetch brings `refs/remotes/origin/remote-only` back.
    pub fn seed_remote_only_branch(&self) -> Result<()> {
        git(
            &self.repo,
            &["push", "origin", "caller:refs/heads/remote-only"],
        )?;
        git(
            &self.repo,
            &["update-ref", "-d", "refs/remotes/origin/remote-only"],
        )?;
        Ok(())
    }

    pub async fn execute(
        &self,
        sql: &str,
        params: &[&(dyn tokio_postgres::types::ToSql + Sync)],
    ) -> Result<()> {
        self.pool.get().await?.execute(sql, params).await?;
        Ok(())
    }

    /// Start an active agent run whose child is `CHILD`, bound to no checkout.
    pub async fn start_run(&self, status: &str) -> Result<()> {
        self.execute(
            "INSERT INTO agent_runs(id, machine_id, parent_session_id, child_session_id, provider, prompt, status) VALUES ($1, $2, $3, $4, 'claude', 'fixture', $5)",
            &[&RUN, &MACHINE, &PARENT, &CHILD, &status],
        )
        .await?;
        self.execute(
            "UPDATE sessions SET agent_run_id = $1 WHERE id = $2",
            &[&RUN, &CHILD],
        )
        .await
    }

    /// The typed MCP entry point for `session`, unwrapped.
    pub async fn mcp_raw(
        &self,
        session: Uuid,
        tool: &str,
        arguments: &Value,
    ) -> Result<Value, DomainError> {
        call_with_session(
            &self.context,
            PROJECT,
            &api_key(),
            VerifiedCurrentSession::from_verified_dispatch(session),
            "gobby-worktrees",
            tool,
            arguments,
        )
        .await
    }

    /// `create_worktree` as the recorder's caller made it, in the recorded envelope: a
    /// result, with Python's proxy dropping a `success: true`.
    pub async fn create(&self, arguments: &Value) -> Value {
        self.envelope(PARENT, "create_worktree", arguments).await
    }

    pub async fn envelope(&self, session: Uuid, tool: &str, arguments: &Value) -> Value {
        let mut result = self
            .mcp_raw(session, tool, arguments)
            .await
            .unwrap_or_else(|err| gobby_core::domain_error::mcp::error_result(&err));
        if result.get("success") == Some(&Value::Bool(true))
            && let Some(object) = result.as_object_mut()
        {
            object.remove("success");
        }
        json!({ "result": result })
    }

    /// The registry's answer to `create_worktree` under a verified tool context.
    pub async fn registry_create(
        &self,
        context: ToolContext,
        arguments: &Value,
    ) -> Result<Result<Value, (String, String)>> {
        let registry = ToolRegistry::new(families(self.context.clone()))?;
        Ok(
            match registry
                .call(
                    "gobby-worktrees",
                    "create_worktree",
                    context,
                    arguments.clone(),
                )
                .await
            {
                Ok(value) => Ok(value),
                Err(ToolError::Failed { code, message }) => Err((code, message)),
                Err(other) => Err(("tool_error".into(), other.to_string())),
            },
        )
    }

    /// Whether the family claims `POST /api/source-control/worktrees`, and its answer to
    /// an admitted request with this JSON body, times as `<datetime>`.
    pub async fn http(&self, caller: Caller, body: &Value) -> Result<Value> {
        const PATH: &str = "/api/source-control/worktrees";
        let (parts, ()) = Request::builder()
            .method(Method::POST)
            .uri(PATH)
            .header("content-type", "application/json")
            .body(())?
            .into_parts();
        let claimed = <CheckoutsFamily as RouteFamily<()>>::claims(&self.family, &parts);
        let mut request = Request::builder()
            .method(Method::POST)
            .uri(PATH)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))?;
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
        let bytes = to_bytes(response.into_body(), 64 * 1024).await?;
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)))
        };
        Ok(json!({ "claimed": claimed, "status": status, "body": mask_times(body) }))
    }
}

/// Wire times as `<datetime>`, as the recorder masks them.
fn mask_times(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, item)| {
                    let time = (key.ends_with("_at") || key == "cleanup_after")
                        && item
                            .as_str()
                            .is_some_and(|text| chrono::DateTime::parse_from_rfc3339(text).is_ok());
                    let item = if time {
                        json!("<datetime>")
                    } else {
                        mask_times(item)
                    };
                    (key, item)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(mask_times).collect()),
        other => other,
    }
}

pub(super) fn repository_state(path: &Path, root: &Path) -> Result<Value> {
    let head = git_try(path, &["rev-parse", "-q", "--verify", "HEAD"])?;
    let head_ref = git_try(path, &["symbolic-ref", "-q", "HEAD"])?;
    let refs: serde_json::Map<String, Value> =
        git(path, &["for-each-ref", "--format=%(refname) %(objectname)"])?
            .lines()
            .filter_map(|line| line.split_once(' '))
            .map(|(name, sha)| (name.to_owned(), json!(sha)))
            .collect();
    let lines = |args: &[&str]| -> Result<Vec<String>> {
        Ok(git(path, args)?.lines().map(str::to_owned).collect())
    };
    let tracked = std::fs::read(path.join("tracked.txt")).ok();
    Ok(json!({
        "head": {
            "ref": head_ref.map(|text| text.trim().to_owned()),
            "sha": head.map(|text| text.trim().to_owned()),
        },
        "refs": refs,
        "status": lines(&["status", "--porcelain=v1", "--untracked-files=all"])?,
        "unmerged": lines(&["ls-files", "-u"])?,
        "worktrees": linked_worktrees(path, root)?,
        "files": {"tracked.txt": tracked.map(|bytes| sha256_hex(&bytes))},
    }))
}

/// The linked worktrees, the main one left out, paths relative to the case root, sorted.
fn linked_worktrees(path: &Path, root: &Path) -> Result<Value> {
    let mut blocks: Vec<(String, Option<String>)> = Vec::new();
    for line in git(path, &["worktree", "list", "--porcelain"])?.lines() {
        let (key, value) = line.split_once(' ').unwrap_or((line, ""));
        if key == "worktree" {
            blocks.push((value.to_owned(), None));
        } else if key == "branch"
            && let Some(last) = blocks.last_mut()
        {
            last.1 = Some(value.to_owned());
        }
    }
    let mut linked: Vec<Value> = blocks
        .into_iter()
        .skip(1)
        .map(|(shown, branch)| {
            let resolved = Path::new(&shown)
                .canonicalize()
                .unwrap_or_else(|_| PathBuf::from(&shown));
            let shown = resolved
                .strip_prefix(root)
                .map(|relative| relative.to_string_lossy().into_owned())
                .unwrap_or(shown);
            json!({"path": shown, "branch": branch})
        })
        .collect();
    linked.sort_by(|left, right| left["path"].as_str().cmp(&right["path"].as_str()));
    Ok(Value::Array(linked))
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The recorded Git state reduced to the keys `repository_state` reads.
pub(super) fn recorded_git(state: &Value) -> Value {
    let mut reduced = serde_json::Map::new();
    for (key, repository) in state.as_object().into_iter().flatten() {
        let value = if key == "bare_refs" {
            repository.clone()
        } else {
            let mut worktrees = repository["worktrees"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            worktrees.sort_by(|left, right| left["path"].as_str().cmp(&right["path"].as_str()));
            json!({
                "head": repository["head"],
                "refs": repository["refs"],
                "status": repository["status"],
                "unmerged": repository["unmerged"],
                "worktrees": worktrees,
                "files": repository["files"],
            })
        };
        reduced.insert(key.clone(), value);
    }
    Value::Object(reduced)
}

pub(super) fn api_key() -> Caller {
    Caller::ApiKey {
        user_id: OWNER.to_string(),
        machine_id: MACHINE.to_string(),
        key_id: Uuid::nil().to_string(),
    }
}

/// The recorded HTTP caller classes the family serves; the front-door admission suite
/// (`ag4_checkouts_admission`) replays the refused classes of this shard at the door.
pub(super) fn admitted_caller(name: &str) -> Option<Caller> {
    match name {
        "api_key" => Some(api_key()),
        "break_glass" => Some(Caller::BreakGlass),
        "ordinary_cookie" => Some(Caller::Browser {
            user_id: OWNER.to_string(),
        }),
        _ => None,
    }
}

/// A create refusal as Python's MCP tool returns it.
pub(super) fn refusal(error: &str, code: &str) -> Value {
    json!({"result": {"success": false, "error": error, "error_code": code}})
}

/// Python's hub-guard refusal of a caller who does not own this machine.
pub(super) fn machine_not_owned() -> Value {
    json!({
        "success": false,
        "error": "machine_not_owned",
        "error_code": "machine_not_owned",
        "stage": "none",
    })
}
