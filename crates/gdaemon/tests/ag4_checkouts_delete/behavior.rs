use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request};
use gobby_agents::CheckoutsFamily;
use gobby_agents::effects::{
    CheckoutRead, CheckoutReadReply, CheckoutStatus, CheckoutStatusRequest, EffectFailure,
    LocalRemoveOutcome, LocalWorkspaceRemove, MachineEffects, MergeOutcome, RemoveOutcome,
    WorkspaceMerge, WorkspaceMode, WorkspaceRemove,
};
use gobby_core::admission::{Admission, Caller};
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_core::write_fence::WriteFence;
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use tempfile::TempDir;
use uuid::Uuid;

const WORKTREE_HTTP: &str = include_str!(
    "../../../../tests/fixtures/port/ag4-checkouts/cases/http-delete-api-source-control-worktrees-worktree-id.json"
);
const CLONE_HTTP: &str = include_str!(
    "../../../../tests/fixtures/port/ag4-checkouts/cases/http-delete-api-source-control-clones-clone-id.json"
);

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Worktree,
    Clone,
}

impl Kind {
    fn plural(self) -> &'static str {
        match self {
            Self::Worktree => "worktrees",
            Self::Clone => "clones",
        }
    }

    fn branch(self) -> &'static str {
        match self {
            Self::Worktree => "existing-worktree",
            Self::Clone => "existing-clone",
        }
    }
}

pub(super) struct Fixture {
    pub family: CheckoutsFamily,
    pub context: FamilyContext,
    pub pool: Arc<Pool>,
    pub project: Uuid,
    pub machine: Uuid,
    owner: Uuid,
    task: Uuid,
    session: Uuid,
    pub id: Uuid,
    pub source: PathBuf,
    pub checkout: PathBuf,
    _home: TempDir,
    pub(super) _database: RunDatabase,
    pub kind: Kind,
}

fn git(directory: &Path, arguments: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .current_dir(directory)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(arguments)
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "fixture git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

impl Fixture {
    pub async fn open(kind: Kind) -> Result<Self> {
        Self::open_with_effects(kind, None).await
    }

    async fn open_with_effects(
        kind: Kind,
        effects: Option<Arc<dyn MachineEffects>>,
    ) -> Result<Self> {
        let fixture = tokio::task::spawn_blocking(move || Self::prepare(kind, effects)).await??;
        <CheckoutsFamily as RouteFamily<()>>::start(&fixture.family, &fixture.context)
            .await
            .map_err(|error| anyhow::anyhow!("checkout family start: {error:?}"))?;
        // Keep the fixture's family and DB owned together for the full request.
        Ok(fixture)
    }

    fn prepare(kind: Kind, effects: Option<Arc<dyn MachineEffects>>) -> Result<Self> {
        let database =
            crate::fixture_database::ready_database().context("isolated AG-4 test hub")?;
        let home = tempfile::tempdir()?;
        let project = Uuid::new_v4();
        let machine = Uuid::new_v4();
        let owner = Uuid::new_v4();
        let id = Uuid::new_v4();
        let task = Uuid::new_v4();
        let session = Uuid::new_v4();
        std::fs::write(home.path().join("machine_id"), machine.to_string())?;
        let canonical_home = home.path().canonicalize()?;
        let source = canonical_home.join("source");
        let checkout = canonical_home
            .join(kind.plural())
            .join("synthetic-launch-project")
            .join(kind.branch());
        std::fs::create_dir(&source)?;
        std::fs::create_dir_all(checkout.parent().context("checkout parent")?)?;
        git(&source, &["init", "--initial-branch=main"])?;
        git(&source, &["config", "user.name", "AG-4 fixture"])?;
        git(&source, &["config", "user.email", "ag4@example.invalid"])?;
        std::fs::write(source.join("tracked.txt"), "fixture\n")?;
        git(&source, &["add", "tracked.txt"])?;
        git(&source, &["commit", "-m", "fixture"])?;
        let source_text = source.to_str().context("source path")?;
        let checkout_text = checkout.to_str().context("checkout path")?;
        match kind {
            Kind::Worktree => {
                git(
                    &source,
                    &["worktree", "add", "-b", kind.branch(), checkout_text],
                )?;
            }
            Kind::Clone => {
                git(&source, &["branch", kind.branch()])?;
                git(
                    home.path(),
                    &[
                        "clone",
                        "--no-hardlinks",
                        "--branch",
                        kind.branch(),
                        source_text,
                        checkout_text,
                    ],
                )?;
            }
        }
        let mut db = connect_readwrite_without_grant(database.url())?;
        db.execute(
            "INSERT INTO users(id, email, name, password_hash) VALUES ($1, 'ag4@example.invalid', 'AG-4 fixture', 'fixture')",
            &[&owner],
        )?;
        db.execute(
            "INSERT INTO machines(id, hostname, owner_user_id) VALUES ($1, 'ag4-fixture', $2)",
            &[&machine, &owner],
        )?;
        db.execute(
            "INSERT INTO projects(id, name) VALUES ($1, 'synthetic-launch-project')",
            &[&project],
        )?;
        db.execute(
            "INSERT INTO project_checkouts(machine_id, project_id, root_path) VALUES ($1, $2, $3)",
            &[&machine, &project, &source_text],
        )?;
        match kind {
            Kind::Worktree => {
                db.execute(
                    "INSERT INTO worktrees(id, project_id, machine_id, branch_name, worktree_path) VALUES ($1, $2, $3, $4, $5)",
                    &[&id, &project, &machine, &kind.branch(), &checkout_text],
                )?;
                db.execute(
                    "INSERT INTO tasks(id, project_id, title, validation_criteria) VALUES ($1, $2, 'checkout fixture', 'clear artifact ref')",
                    &[&task, &project],
                )?;
                db.execute(
                    "INSERT INTO task_artifacts (task_id, worktree_id, worktree_path, target_branch)
                     VALUES ($1, $2, $3, 'main')
                     ON CONFLICT (task_id) DO UPDATE
                     SET worktree_id=EXCLUDED.worktree_id, worktree_path=EXCLUDED.worktree_path,
                         target_branch=EXCLUDED.target_branch",
                    &[&task, &id, &checkout_text],
                )?;
                db.execute(
                    "INSERT INTO sessions(id, external_id, machine_id, source, project_id, status, workspace_path) VALUES ($1, 'expired-checkout', $2, 'test', $3, 'expired', $4)",
                    &[&session, &machine, &project, &checkout_text],
                )?;
            }
            Kind::Clone => {
                db.execute(
                    "INSERT INTO clones(id, project_id, machine_id, branch_name, clone_path, remote_url) VALUES ($1, $2, $3, $4, $5, $6)",
                    &[&id, &project, &machine, &kind.branch(), &checkout_text, &source_text],
                )?;
            }
        }
        const FIXTURE_DEPLOYMENT: &str = "checkout-delete-fixture-default";
        db.execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ($1, 1, 'fixture-signing-placeholder')",
            &[&FIXTURE_DEPLOYMENT],
        )?;
        drop(db);
        let pool = Arc::new(
            Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-ag4-delete-fixture".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?
            .with_fence(WriteFence::new(FIXTURE_DEPLOYMENT, 1)),
        );
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let mut extensions = Extensions::new();
        let effects = effects.unwrap_or_else(|| {
            Arc::new(gobby_daemon::agent_effects::AgentEffects::new(
                canonical_home.clone(),
                None,
                Arc::clone(&pool),
            ))
        });
        extensions.insert(effects);

        let context = FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::clone(&pool)),
            config,
            home: canonical_home,
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        });
        Ok(Self {
            family: CheckoutsFamily::new(),
            context,
            pool,
            project,
            machine,
            owner,
            task,
            session,
            id,
            source,
            checkout,
            kind,
            _home: home,
            _database: database,
        })
    }

    pub async fn http_delete(&self) -> Result<(u16, Value)> {
        let mut request = Request::builder()
            .method(Method::DELETE)
            .uri(format!(
                "/api/source-control/{}/{}",
                self.kind.plural(),
                self.id
            ))
            .body(Body::empty())?;
        request
            .extensions_mut()
            .insert(Admission::Admitted(Caller::BreakGlass));
        let response = <CheckoutsFamily as RouteFamily<()>>::serve_claim(
            &self.family,
            &(),
            ([127, 0, 0, 1], 4100).into(),
            request,
        )
        .await
        .expect_err("native DELETE must answer directly");
        let status = response.status().as_u16();
        let body = to_bytes(response.into_body(), 64 * 1024).await?;
        // The dormant base returns an empty NOT_IMPLEMENTED body; preserve it for the status red.
        let value = if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body)?
        };
        Ok((status, value))
    }

    pub async fn row_status(&self) -> Result<Option<String>> {
        let connection = self.pool.get().await?;
        let query = match self.kind {
            Kind::Worktree => "SELECT status FROM worktrees WHERE id = $1",
            Kind::Clone => "SELECT status FROM clones WHERE id = $1",
        };
        Ok(connection
            .query_opt(query, &[&self.id])
            .await?
            .map(|row| row.get(0)))
    }

    pub async fn assert_deleted(&self) -> Result<()> {
        assert_eq!(
            self.row_status().await?,
            None,
            "deleted checkout row must disappear"
        );
        assert!(
            !self.checkout.exists(),
            "deleted checkout directory must disappear"
        );
        match self.kind {
            Kind::Worktree => {
                assert!(
                    !git(&self.source, &["branch", "--list", self.kind.branch()])?
                        .contains(self.kind.branch())
                );
                assert!(
                    !git(&self.source, &["worktree", "list", "--porcelain"])?
                        .contains(self.checkout.to_str().context("checkout path")?)
                );
            }
            Kind::Clone => assert!(
                git(&self.source, &["branch", "--list", self.kind.branch()])?
                    .contains(self.kind.branch())
            ),
        }
        Ok(())
    }
}

#[tokio::test]
async fn stale_lease_refuses_delete_reservation() -> Result<()> {
    use crate::ag4_checkouts_fence::{arm, rotate};
    let fixture = Fixture::open(Kind::Worktree).await?;
    let before = fixture.row_status().await?;
    let owner = arm(&fixture._database, &fixture.pool).await?;
    rotate(&owner).await?;
    let (status, reply) = fixture.http_delete().await?;
    assert_eq!(fixture.row_status().await?, before, "{reply}");
    assert!(fixture.checkout.exists());
    assert!(status >= 400, "{reply}");
    Ok(())
}

async fn assert_http_delete(kind: Kind, shard: &str) -> Result<()> {
    let fixture = Fixture::open(kind).await?;
    let recorded: Value = serde_json::from_str(shard)?;
    let expected = &recorded["cases"][0]["envelope"];
    let id = fixture.id.to_string();
    let expected_body: Value = serde_json::from_str(
        &expected["body"]
            .to_string()
            .replace("@worktree@", &id)
            .replace("@clone@", &id),
    )?;
    assert_eq!(fixture.row_status().await?, Some("active".into()));
    assert!(fixture.checkout.exists());
    let (status, body) = fixture.http_delete().await?;
    assert_eq!(
        json!(status),
        expected["status"],
        "recorded HTTP DELETE status"
    );
    assert_eq!(body, expected_body, "recorded HTTP DELETE body");
    fixture.assert_deleted().await?;
    if matches!(kind, Kind::Worktree) {
        fixture.assert_worktree_refs_cleared().await?;
    }
    Ok(())
}

#[tokio::test]
async fn recorded_http_worktree_deletes_row_and_git_state() -> Result<()> {
    assert_http_delete(Kind::Worktree, WORKTREE_HTTP).await
}

async fn seed_index_selector(
    fixture: &Fixture,
    machine: Uuid,
    project: Uuid,
    root: &Path,
) -> Result<()> {
    let connection = fixture.pool.get().await?;
    connection
        .execute(
            "INSERT INTO code_indexed_projects (id) VALUES ($1) ON CONFLICT DO NOTHING",
            &[&project],
        )
        .await?;
    let root = root.to_str().context("fixture path is UTF-8")?;
    connection
        .execute(
            "INSERT INTO code_indexed_project_states (machine_id, project_id, root_path)
             VALUES ($1, $2, $3)",
            &[&machine, &project, &root],
        )
        .await?;
    Ok(())
}

async fn selector_exists(fixture: &Fixture, machine: Uuid, project: Uuid) -> Result<bool> {
    let connection = fixture.pool.get().await?;
    let row = connection
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM code_indexed_project_states
             WHERE machine_id=$1 AND project_id=$2)",
            &[&machine, &project],
        )
        .await?;
    Ok(row.get(0))
}

#[tokio::test]
async fn confirmed_worktree_removal_retires_only_its_proved_index_selector() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    let root = fixture.checkout.canonicalize()?;
    let overlay = gobby_core::project::code_index_id_for_canonical_root(&root).parse()?;
    let ambiguous = Uuid::new_v4();
    let foreign = Uuid::new_v4();
    {
        let connection = fixture.pool.get().await?;
        connection
            .execute(
                "INSERT INTO machines(id, hostname, owner_user_id) VALUES ($1, 'index-peer', $2)",
                &[&foreign, &fixture.owner],
            )
            .await?;
    }
    for (machine, project, path) in [
        (fixture.machine, overlay, root.as_path()),
        (fixture.machine, ambiguous, root.as_path()),
        (fixture.machine, fixture.project, fixture.source.as_path()),
        (foreign, overlay, Path::new("/foreign/index-peer")),
    ] {
        seed_index_selector(&fixture, machine, project, path).await?;
    }

    let (status, _) = fixture.http_delete().await?;
    assert_eq!(
        status, 200,
        "worktree removal must complete before retirement"
    );
    fixture.assert_deleted().await?;

    assert!(
        !selector_exists(&fixture, fixture.machine, overlay).await?,
        "confirmed worktree removal left its overlay selector behind"
    );
    assert!(selector_exists(&fixture, fixture.machine, ambiguous).await?);
    assert!(selector_exists(&fixture, fixture.machine, fixture.project).await?);
    assert!(selector_exists(&fixture, foreign, overlay).await?);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn symlinked_worktree_is_refused_before_removal_and_preserves_selectors() -> Result<()> {
    let effects = RemoteEffects::new(RemoveOutcome::Removed, false);
    let fixture = Fixture::open_with_effects(Kind::Worktree, Some(effects.clone())).await?;
    let target = fixture.checkout.with_file_name("live-overlay");
    std::fs::rename(&fixture.checkout, &target)?;
    std::os::unix::fs::symlink(&target, &fixture.checkout)?;
    let recorded_id =
        gobby_core::project::code_index_id_for_canonical_root(&fixture.checkout).parse::<Uuid>()?;
    let target_id =
        gobby_core::project::code_index_id_for_canonical_root(&target).parse::<Uuid>()?;
    seed_index_selector(&fixture, fixture.machine, recorded_id, &fixture.checkout).await?;
    seed_index_selector(&fixture, fixture.machine, target_id, &target).await?;

    let (status, _) = fixture.http_delete().await?;

    assert_eq!(status, 409);
    assert!(
        effects
            .local_calls
            .lock()
            .expect("fixture calls")
            .is_empty()
    );
    assert_eq!(
        fixture.row_status().await?,
        Some("active".into()),
        "the unresolved path keeps its registry row"
    );
    assert!(selector_exists(&fixture, fixture.machine, recorded_id).await?);
    assert!(selector_exists(&fixture, fixture.machine, target_id).await?);
    let connection = fixture.pool.get().await?;
    let retained: i64 = connection
        .query_one(
            "SELECT COUNT(*) FROM code_indexed_projects WHERE id=ANY($1)",
            &[&[recorded_id, target_id].as_slice()],
        )
        .await?
        .get(0);
    assert_eq!(retained, 2);
    assert!(std::fs::symlink_metadata(&fixture.checkout)?.is_symlink());
    assert_eq!(
        std::fs::read_to_string(target.join("tracked.txt"))?,
        "fixture\n"
    );
    Ok(())
}

#[tokio::test]
async fn recorded_http_clone_deletes_row_and_local_tree() -> Result<()> {
    assert_http_delete(Kind::Clone, CLONE_HTTP).await
}

#[tokio::test]
async fn clone_delete_clears_its_artifact_base_and_preserves_the_worktree_base() -> Result<()> {
    let fixture = Fixture::open(Kind::Clone).await?;
    let clone_path = fixture.checkout.to_str().context("clone path")?;
    let retained_path = fixture.checkout.with_file_name("retained-worktree");
    let retained_path = retained_path.to_str().context("retained worktree path")?;
    let retained_worktree = Uuid::new_v4();
    let retained_task = Uuid::new_v4();
    let base = "0123456789abcdef0123456789abcdef01234567";
    let connection = fixture.pool.get().await?;
    connection
        .execute(
            "INSERT INTO tasks (id, project_id, title, validation_criteria)
             VALUES ($1, $3, 'deleted checkout', 'fixture'), ($2, $3, 'retained checkout', 'fixture')",
            &[&fixture.task, &retained_task, &fixture.project],
        )
        .await?;
    connection
        .execute(
            "INSERT INTO worktrees (id, project_id, machine_id, branch_name, worktree_path)
             VALUES ($1, $2, $3, 'retained-worktree', $4)",
            &[
                &retained_worktree,
                &fixture.project,
                &fixture.machine,
                &retained_path,
            ],
        )
        .await?;
    connection
        .execute(
            "INSERT INTO task_artifacts (task_id, clone_id, clone_path, base_commit_sha, target_branch)
             VALUES ($1, $2, $3, $4, 'main')",
            &[&fixture.task, &fixture.id, &clone_path, &base],
        )
        .await?;
    connection
        .execute(
            "INSERT INTO task_artifacts (task_id, worktree_id, worktree_path, base_commit_sha)
             VALUES ($1, $2, $3, $4)",
            &[&retained_task, &retained_worktree, &retained_path, &base],
        )
        .await?;
    drop(connection);

    let (status, body) = fixture.http_delete().await?;

    assert_eq!(status, 200, "{body}");
    fixture.assert_deleted().await?;
    let connection = fixture.pool.get().await?;
    let deleted = connection
        .query_one(
            "SELECT clone_id, clone_path, base_commit_sha, target_branch
             FROM task_artifacts WHERE task_id=$1",
            &[&fixture.task],
        )
        .await?;
    assert_eq!(deleted.get::<_, Option<Uuid>>(0), None);
    assert_eq!(deleted.get::<_, Option<String>>(1), None);
    assert_eq!(deleted.get::<_, Option<String>>(2), None);
    assert_eq!(deleted.get::<_, String>(3), "main");
    let retained = connection
        .query_one(
            "SELECT worktree_id, worktree_path, base_commit_sha FROM task_artifacts WHERE task_id=$1",
            &[&retained_task],
        )
        .await?;
    assert_eq!(retained.get::<_, Uuid>(0), retained_worktree);
    assert_eq!(retained.get::<_, String>(1), retained_path);
    assert_eq!(retained.get::<_, String>(2), base);
    Ok(())
}

const WORKTREE_MCP: &str = include_str!(
    "../../../../tests/fixtures/port/ag4-checkouts/cases/mcp-gobby-worktrees-delete-worktree.json"
);
const CLONE_MCP: &str = include_str!(
    "../../../../tests/fixtures/port/ag4-checkouts/cases/mcp-gobby-clones-delete-clone.json"
);

impl Fixture {
    async fn mcp_delete(&self, arguments: &Value) -> Value {
        let (server, tool) = match self.kind {
            Kind::Worktree => ("gobby-worktrees", "delete_worktree"),
            Kind::Clone => ("gobby-clones", "delete_clone"),
        };
        let caller = Caller::ApiKey {
            user_id: self.owner.to_string(),
            machine_id: self.machine.to_string(),
            key_id: Uuid::nil().to_string(),
        };
        gobby_agents::mcp::call(
            &self.context,
            self.project,
            &caller,
            server,
            tool,
            arguments,
        )
        .await
        .unwrap_or_else(|err| gobby_core::domain_error::mcp::error_result(&err))
    }

    async fn assert_worktree_refs_cleared(&self) -> Result<()> {
        let connection = self.pool.get().await?;
        let task = connection
            .query_one(
                "SELECT worktree_id, worktree_path, base_commit_sha, target_branch
                 FROM task_artifacts WHERE task_id=$1",
                &[&self.task],
            )
            .await?;
        assert_eq!(task.get::<_, Option<Uuid>>(0), None);
        assert_eq!(task.get::<_, Option<String>>(1), None);
        assert_eq!(task.get::<_, Option<String>>(2), None);
        assert_eq!(task.get::<_, String>(3), "main");
        let session = connection
            .query_one(
                "SELECT workspace_path, workspace_generation FROM sessions WHERE id = $1",
                &[&self.session],
            )
            .await?;
        assert_eq!(session.get::<_, Option<String>>(0), None);
        assert_eq!(session.get::<_, i32>(1), 1);
        Ok(())
    }
}

fn recorded_mcp_case(shard: &str, variant: &str) -> Value {
    let shard: Value = serde_json::from_str(shard).expect("recorded MCP shard");
    shard["cases"]
        .as_array()
        .expect("recorded cases")
        .iter()
        .find(|case| case["variant"] == variant)
        .expect("recorded variant")
        .clone()
}

fn materialize(case: &Value, fixture: &Fixture, unknown: Uuid) -> Result<Value> {
    let result = case
        .to_string()
        .replace("@worktree@", &fixture.id.to_string())
        .replace("@clone@", &fixture.id.to_string())
        .replace("@project@", &fixture.project.to_string())
        .replace("@uuid:1@", &unknown.to_string())
        .replace(
            "<case>/gobby/worktrees/synthetic-launch-project/existing-worktree",
            fixture.checkout.to_str().context("checkout path")?,
        );
    Ok(serde_json::from_str(&result)?)
}

async fn assert_mcp_delete(kind: Kind, shard: &str, variant: &str) -> Result<()> {
    let fixture = Fixture::open(kind).await?;
    let recorded = materialize(&recorded_mcp_case(shard, variant), &fixture, Uuid::new_v4())?;
    let expected = &recorded["envelope"]["result"];
    let reply = fixture.mcp_delete(&recorded["arguments"]).await;
    // First assertion is a recorded semantic field even while the entry point is a stub.
    match kind {
        Kind::Worktree => assert_eq!(
            reply["event"]["event_type"], expected["event"]["event_type"],
            "MCP worktree deletion event"
        ),
        Kind::Clone => assert_eq!(
            reply["message"], expected["message"],
            "MCP clone deletion message"
        ),
    }
    assert_eq!(&reply, expected, "recorded MCP reply");
    fixture.assert_deleted().await?;
    if matches!(kind, Kind::Worktree) {
        fixture.assert_worktree_refs_cleared().await?;
    }
    Ok(())
}

#[tokio::test]
async fn recorded_mcp_worktree_delete_default() -> Result<()> {
    assert_mcp_delete(Kind::Worktree, WORKTREE_MCP, "default").await
}

#[tokio::test]
async fn recorded_mcp_clone_delete_default() -> Result<()> {
    assert_mcp_delete(Kind::Clone, CLONE_MCP, "default").await
}

#[tokio::test]
async fn recorded_mcp_worktree_delete_explicit_force() -> Result<()> {
    assert_mcp_delete(Kind::Worktree, WORKTREE_MCP, "explicit").await
}

#[tokio::test]
async fn recorded_mcp_clone_delete_explicit_force() -> Result<()> {
    assert_mcp_delete(Kind::Clone, CLONE_MCP, "explicit").await
}

async fn assert_mcp_missing(kind: Kind, shard: &str) -> Result<()> {
    let fixture = Fixture::open(kind).await?;
    let recorded = materialize(
        &recorded_mcp_case(shard, "unknown-id"),
        &fixture,
        Uuid::new_v4(),
    )?;
    let reply = fixture.mcp_delete(&recorded["arguments"]).await;
    let expected = &recorded["envelope"]["result"];
    match kind {
        Kind::Worktree => assert_eq!(reply["already_deleted"], expected["already_deleted"]),
        Kind::Clone => assert_eq!(reply["error"], expected["error"]),
    }
    assert_eq!(&reply, expected);
    assert_eq!(fixture.row_status().await?, Some("active".into()));
    assert!(fixture.checkout.exists());
    Ok(())
}

#[tokio::test]
async fn recorded_mcp_worktree_delete_unknown_id() -> Result<()> {
    assert_mcp_missing(Kind::Worktree, WORKTREE_MCP).await
}

#[tokio::test]
async fn recorded_mcp_clone_delete_unknown_id() -> Result<()> {
    assert_mcp_missing(Kind::Clone, CLONE_MCP).await
}

async fn assert_mcp_null_force(kind: Kind, shard: &str) -> Result<()> {
    let fixture = Fixture::open(kind).await?;
    let recorded = materialize(&recorded_mcp_case(shard, "null"), &fixture, Uuid::new_v4())?;
    let reply = fixture.mcp_delete(&recorded["arguments"]).await;
    let expected = &recorded["envelope"]["result"];
    assert_eq!(
        reply["validation_errors"], expected["validation_errors"],
        "recorded force-type refusal"
    );
    assert_eq!(reply["error_code"], expected["error_code"]);
    assert_eq!(&reply, expected);
    assert_eq!(fixture.row_status().await?, Some("active".into()));
    assert!(fixture.checkout.exists());
    Ok(())
}

#[tokio::test]
async fn recorded_mcp_worktree_delete_null_force() -> Result<()> {
    assert_mcp_null_force(Kind::Worktree, WORKTREE_MCP).await
}

#[tokio::test]
async fn recorded_mcp_clone_delete_null_force() -> Result<()> {
    assert_mcp_null_force(Kind::Clone, CLONE_MCP).await
}

#[tokio::test]
async fn dirty_worktree_refusal_restores_status_and_preserves_content() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    let root = fixture.checkout.canonicalize()?;
    let overlay = gobby_core::project::code_index_id_for_canonical_root(&root).parse()?;
    seed_index_selector(&fixture, fixture.machine, overlay, &root).await?;
    std::fs::write(
        fixture.checkout.join("tracked.txt"),
        "unfinished local work\n",
    )?;
    let reply = fixture
        .mcp_delete(&json!({"worktree_id": fixture.id}))
        .await;
    assert_eq!(
        reply["uncommitted_changes"], true,
        "dirty worktree must identify the refusal"
    );
    assert_eq!(reply["success"], false);
    assert_eq!(fixture.row_status().await?, Some("active".into()));
    assert!(selector_exists(&fixture, fixture.machine, overlay).await?);
    assert_eq!(
        std::fs::read_to_string(fixture.checkout.join("tracked.txt"))?,
        "unfinished local work\n"
    );
    Ok(())
}

struct RemoteEffects {
    outcome: RemoveOutcome,
    frames: std::sync::Mutex<Vec<(Uuid, WorkspaceRemove)>>,
    local_calls: std::sync::Mutex<Vec<LocalWorkspaceRemove>>,
    pause: bool,
    started: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

impl RemoteEffects {
    fn new(outcome: RemoveOutcome, pause: bool) -> Arc<Self> {
        Arc::new(Self {
            outcome,
            frames: std::sync::Mutex::new(Vec::new()),
            local_calls: std::sync::Mutex::new(Vec::new()),
            pause,
            started: tokio::sync::Notify::new(),
            resume: tokio::sync::Notify::new(),
        })
    }
}

fn unexpected_effect() -> EffectFailure {
    EffectFailure {
        code: "unexpected_fixture_effect".into(),
        stage: None,
    }
}

impl MachineEffects for RemoteEffects {
    fn workspace_merge(
        &self,
        _machine_id: Uuid,
        _request: WorkspaceMerge,
    ) -> gobby_core::route_family::BoxFut<'_, Result<MergeOutcome, EffectFailure>> {
        Box::pin(async { Err(unexpected_effect()) })
    }

    fn workspace_remove(
        &self,
        machine_id: Uuid,
        request: WorkspaceRemove,
    ) -> gobby_core::route_family::BoxFut<'_, Result<RemoveOutcome, EffectFailure>> {
        Box::pin(async move {
            self.frames
                .lock()
                .expect("recorded node frames")
                .push((machine_id, request));
            self.started.notify_one();
            if self.pause {
                self.resume.notified().await;
            }
            Ok(self.outcome)
        })
    }

    fn checkout_status(
        &self,
        _machine_id: Uuid,
        _request: CheckoutStatusRequest,
    ) -> gobby_core::route_family::BoxFut<'_, Result<CheckoutStatus, EffectFailure>> {
        Box::pin(async { Err(unexpected_effect()) })
    }

    fn checkout_read(
        &self,
        _machine_id: Uuid,
        _request: CheckoutRead,
    ) -> gobby_core::route_family::BoxFut<'_, Result<CheckoutReadReply, EffectFailure>> {
        Box::pin(async { Err(unexpected_effect()) })
    }

    fn local_workspace_remove(
        &self,
        request: LocalWorkspaceRemove,
    ) -> gobby_core::route_family::BoxFut<'_, LocalRemoveOutcome> {
        Box::pin(async move {
            self.local_calls
                .lock()
                .expect("recorded local removals")
                .push(request);
            self.started.notify_one();
            if self.pause {
                self.resume.notified().await;
            }
            if self.outcome == RemoveOutcome::Removed {
                return LocalRemoveOutcome::Removed;
            }
            LocalRemoveOutcome::Refused {
                error: "Worktree has uncommitted changes. Use force=True to delete anyway.".into(),
                error_code: None,
                uncommitted_changes: true,
            }
        })
    }
}

const REMOTE_REMOVE: &str =
    include_str!("../../../../tests/contracts/checkouts_remote/cases/remote_remove.json");

fn remote_case(id: &str) -> Value {
    let corpus: Value = serde_json::from_str(REMOTE_REMOVE).expect("remote remove corpus");
    corpus["cases"]
        .as_array()
        .expect("remote cases")
        .iter()
        .find(|case| case["id"] == id)
        .expect("remote remove case")
        .clone()
}

impl Fixture {
    async fn relocate_to_remote(&self, remote: Uuid, payload: &Value) -> Result<()> {
        // Every name is recorded fixture data; no connection to the synthetic remote machine.
        let connection = self.pool.get().await?;
        connection.execute("INSERT INTO machines(id, hostname, owner_user_id) VALUES ($1, 'ag4-remote-fixture', $2)", &[&remote, &self.owner]).await?;
        let source = payload["source_root"]
            .as_str()
            .context("remote source root")?;
        connection.execute("INSERT INTO project_checkouts(machine_id, project_id, root_path) VALUES ($1, $2, $3)", &[&remote, &self.project, &source]).await?;
        let branch = payload["branch_name"].as_str().context("remote branch")?;
        let path = payload["path"].as_str().context("remote path")?;
        match self.kind {
            Kind::Worktree => {
                connection.execute("UPDATE worktrees SET machine_id=$1, branch_name=$2, worktree_path=$3 WHERE id=$4", &[&remote, &branch, &path, &self.id]).await?;
                connection
                    .execute(
                        "UPDATE sessions SET machine_id=$1, workspace_path=$2 WHERE id=$3",
                        &[&remote, &path, &self.session],
                    )
                    .await?;
            }
            Kind::Clone => {
                connection.execute("UPDATE clones SET machine_id=$1, branch_name=$2, clone_path=$3 WHERE id=$4", &[&remote, &branch, &path, &self.id]).await?;
            }
        }
        Ok(())
    }
}

fn materialize_remote(case: &Value, fixture: &Fixture, remote: Uuid) -> Result<Value> {
    let text = case
        .to_string()
        .replace("@remote-machine@", &remote.to_string())
        .replace("@local-machine@", &fixture.machine.to_string())
        .replace("@project@", &fixture.project.to_string())
        .replace("@worktree:main@", &fixture.id.to_string())
        .replace("@clone:main@", &fixture.id.to_string());
    Ok(serde_json::from_str(&text)?)
}

fn assert_remote_frame(
    effects: &RemoteEffects,
    remote: Uuid,
    payload: &Value,
    kind: Kind,
) -> Result<()> {
    let frames = effects.frames.lock().expect("captured remote frames");
    assert_eq!(
        frames.len(),
        1,
        "ordinary remote DELETE must send one recorded workspace.remove frame"
    );
    let (machine_id, actual) = &frames[0];
    assert_eq!(*machine_id, remote);
    let expected = WorkspaceRemove {
        project_id: payload["project_id"].as_str().context("project id")?.into(),
        mode: match kind {
            Kind::Worktree => WorkspaceMode::Worktree,
            Kind::Clone => WorkspaceMode::Clone,
        },
        path: payload["path"].as_str().context("remote path")?.into(),
        branch_name: payload["branch_name"].as_str().context("branch")?.into(),
        source_root: payload["source_root"]
            .as_str()
            .context("source root")?
            .into(),
        force: payload["force"].as_bool().context("force")?,
        force_delete_branch: payload["force_delete_branch"]
            .as_bool()
            .context("force branch")?,
        merged_into: payload["merged_into"].as_str().map(str::to_owned),
    };
    assert_eq!(*actual, expected);
    Ok(())
}

async fn replay_remote(kind: Kind, id: &str, outcome: RemoveOutcome) -> Result<()> {
    let effects = RemoteEffects::new(outcome, false);
    let fixture = Fixture::open_with_effects(kind, Some(effects.clone())).await?;
    let remote = Uuid::new_v4();
    let recorded = materialize_remote(&remote_case(id), &fixture, remote)?;
    let payload = &recorded["expect"]["frames"][0]["payload"];
    fixture.relocate_to_remote(remote, payload).await?;
    let reply = fixture.mcp_delete(&recorded["input"]["args"]).await;
    let expected = &recorded["expect"]["result"];
    assert_eq!(
        reply["success"], expected["success"],
        "recorded remote DELETE outcome"
    );
    assert_eq!(&reply, expected);
    assert_remote_frame(&effects, remote, payload, kind)?;
    if outcome == RemoveOutcome::Removed {
        assert_eq!(fixture.row_status().await?, None);
        if matches!(kind, Kind::Worktree) {
            let connection = fixture.pool.get().await?;
            let session = connection
                .query_one(
                    "SELECT workspace_path, workspace_generation FROM sessions WHERE id=$1",
                    &[&fixture.session],
                )
                .await?;
            assert_eq!(session.get::<_, Option<String>>(0), None);
            assert_eq!(session.get::<_, i32>(1), 1);
        }
    } else {
        assert_eq!(fixture.row_status().await?, Some("active".into()));
    }
    // Remote operations never touch the local fixture checkout.
    assert!(fixture.checkout.exists());
    Ok(())
}

#[tokio::test]
async fn remote_worktree_delete_routes_and_clears_row() -> Result<()> {
    replay_remote(
        Kind::Worktree,
        "delete-node-worktree-removed-deletes-the-row",
        RemoveOutcome::Removed,
    )
    .await
}

#[tokio::test]
async fn remote_clone_delete_routes_and_clears_row() -> Result<()> {
    replay_remote(
        Kind::Clone,
        "delete-node-clone-removed-deletes-the-row",
        RemoveOutcome::Removed,
    )
    .await
}

#[tokio::test]
async fn remote_dirty_worktree_keeps_row_and_restores_status() -> Result<()> {
    replay_remote(
        Kind::Worktree,
        "delete-node-worktree-dirty-keeps-the-row",
        RemoveOutcome::Dirty,
    )
    .await
}

#[tokio::test]
async fn remote_unmerged_worktree_keeps_row_and_restores_status() -> Result<()> {
    replay_remote(
        Kind::Worktree,
        "delete-node-worktree-unmerged-keeps-the-row",
        RemoveOutcome::Unmerged,
    )
    .await
}

#[tokio::test]
async fn remote_worktree_delete_restores_status_and_serializes_removers() -> Result<()> {
    let effects = RemoteEffects::new(RemoveOutcome::Dirty, true);
    let fixture = Fixture::open_with_effects(Kind::Worktree, Some(effects.clone())).await?;
    let remote = Uuid::new_v4();
    let recorded = materialize_remote(
        &remote_case("delete-node-worktree-dirty-keeps-the-row"),
        &fixture,
        remote,
    )?;
    let payload = &recorded["expect"]["frames"][0]["payload"];
    fixture.relocate_to_remote(remote, payload).await?;
    let args = &recorded["input"]["args"];
    let first = fixture.mcp_delete(args);
    tokio::pin!(first);
    let started = tokio::select! {
        _ = effects.started.notified() => true,
        _ = &mut first => false,
        _ = tokio::time::sleep(Duration::from_secs(10)) => false,
    };
    assert!(
        started,
        "the first remote delete must reach MachineEffects before returning"
    );
    let status = fixture.row_status().await?;
    assert_eq!(
        status,
        Some("deleting".into()),
        "row status before first destructive step"
    );
    let second = tokio::time::timeout(Duration::from_secs(5), fixture.mcp_delete(args)).await?;
    assert_eq!(second["error_code"], "worktree_removal_in_progress");
    effects.resume.notify_one();
    let reply = first.await;
    assert_eq!(reply["error_code"], "dirty");
    assert_eq!(fixture.row_status().await?, Some("active".into()));
    assert_remote_frame(&effects, remote, payload, Kind::Worktree)
}

#[tokio::test]
async fn remote_clone_busy_keeps_row() -> Result<()> {
    replay_remote(
        Kind::Clone,
        "delete-node-clone-busy-is-refused",
        RemoveOutcome::Busy,
    )
    .await
}

#[tokio::test]
async fn recorded_remote_delete_flags_reach_typed_frame() -> Result<()> {
    replay_remote(
        Kind::Worktree,
        "delete-flags-reach-the-remove-frame",
        RemoveOutcome::Removed,
    )
    .await
}

async fn remote_http(kind: Kind, id: &str) -> Result<()> {
    let effects = RemoteEffects::new(RemoveOutcome::Removed, false);
    let fixture = Fixture::open_with_effects(kind, Some(effects.clone())).await?;
    let remote = Uuid::new_v4();
    let recorded = materialize_remote(&remote_case(id), &fixture, remote)?;
    let payload = &recorded["expect"]["frames"][0]["payload"];
    fixture.relocate_to_remote(remote, payload).await?;
    let (status, body) = fixture.http_delete().await?;
    assert_eq!(status, 200, "remote HTTP DELETE outcome");
    assert_eq!(
        body,
        json!({"success": true, "id": fixture.id, "git_deleted": true})
    );
    assert_remote_frame(&effects, remote, payload, kind)?;
    assert_eq!(fixture.row_status().await?, None);
    assert!(fixture.checkout.exists());
    Ok(())
}

#[tokio::test]
async fn remote_http_worktree_delete_dispatches_to_owner() -> Result<()> {
    remote_http(
        Kind::Worktree,
        "delete-node-worktree-removed-deletes-the-row",
    )
    .await
}

#[tokio::test]
async fn remote_http_clone_delete_dispatches_to_owner() -> Result<()> {
    remote_http(Kind::Clone, "delete-node-clone-removed-deletes-the-row").await
}

#[tokio::test]
async fn remote_http_worktree_delete_refuses_a_durable_stop_hold_before_dispatch() -> Result<()> {
    remote_worktree_delete_with_stop_metadata(|marker| json!({ "remote_stop": marker }), true)
        .await?;
    Ok(())
}

#[tokio::test]
async fn remote_worktree_delete_refuses_a_malformed_stop_marker() -> Result<()> {
    remote_worktree_delete_with_stop_metadata(|_| json!({ "remote_stop": [] }), true).await?;
    Ok(())
}

#[tokio::test]
async fn remote_http_worktree_delete_refuses_a_hold_in_string_metadata() -> Result<()> {
    remote_worktree_delete_with_stop_metadata(
        |marker| json!(json!({ "remote_stop": marker }).to_string()),
        true,
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn remote_http_worktree_delete_allows_a_well_formed_foreign_run_marker() -> Result<()> {
    remote_worktree_delete_with_stop_metadata(
        |mut marker| {
            marker["run_id"] = json!(Uuid::new_v4());
            json!({ "remote_stop": marker })
        },
        false,
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn remote_http_clone_delete_refuses_a_durable_stop_hold_before_dispatch() -> Result<()> {
    remote_delete_with_stop_metadata(Kind::Clone, |marker| json!({ "remote_stop": marker }), true)
        .await
}

/// The old agent may still work in the checkout when its machine returns.
#[tokio::test]
async fn remote_delete_after_a_release_waits_for_the_proven_stop() -> Result<()> {
    for kind in [Kind::Worktree, Kind::Clone] {
        for stop_pending in [true, false] {
            remote_delete_with_stop_metadata(
                kind,
                |mut marker| {
                    marker["workspace_held"] = json!(false);
                    marker["terminal_stop_pending"] = json!(stop_pending);
                    marker["released"] = json!({
                        "by": "fixture",
                        "at": "2026-12-27T00:00:00Z",
                        "reason": "the machine was wiped",
                    });
                    json!({ "remote_stop": marker })
                },
                stop_pending,
            )
            .await?;
        }
    }
    Ok(())
}

/// Without a readable release record the marker still holds.
#[tokio::test]
async fn remote_delete_refuses_a_released_marker_without_its_record() -> Result<()> {
    for kind in [Kind::Worktree, Kind::Clone] {
        remote_delete_with_stop_metadata(
            kind,
            |mut marker| {
                marker["workspace_held"] = json!(false);
                marker["terminal_stop_pending"] = json!(false);
                json!({ "remote_stop": marker })
            },
            true,
        )
        .await?;
    }
    Ok(())
}

async fn remote_worktree_delete_with_stop_metadata(
    metadata: impl FnOnce(Value) -> Value,
    expected_hold: bool,
) -> Result<()> {
    remote_delete_with_stop_metadata(Kind::Worktree, metadata, expected_hold).await
}

async fn remote_delete_with_stop_metadata(
    kind: Kind,
    metadata: impl FnOnce(Value) -> Value,
    expected_hold: bool,
) -> Result<()> {
    let (case, column) = match kind {
        Kind::Worktree => (
            "delete-node-worktree-removed-deletes-the-row",
            "worktree_id",
        ),
        Kind::Clone => ("delete-node-clone-removed-deletes-the-row", "clone_id"),
    };
    let effects = RemoteEffects::new(RemoveOutcome::Removed, false);
    let fixture = Fixture::open_with_effects(kind, Some(effects.clone())).await?;
    let remote = Uuid::new_v4();
    let recorded = materialize_remote(&remote_case(case), &fixture, remote)?;
    let payload = &recorded["expect"]["frames"][0]["payload"];
    fixture.relocate_to_remote(remote, payload).await?;

    let run = Uuid::new_v4();
    let terminal = Uuid::new_v4();
    let metadata = metadata(json!({
        "run_id": run,
        "terminal_id": terminal,
        "machine_id": remote,
        "attempt_generation": 1,
        "expected_host_epoch": "remote-hold-host",
        "workspace_held": true,
    }));
    let client = fixture.pool.get().await?;
    // Only the worktree fixture stores its session.
    client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
             VALUES ($1, 'held-run', $2, 'test', $3, 'expired') ON CONFLICT (id) DO NOTHING",
            &[&fixture.session, &remote, &fixture.project],
        )
        .await?;
    client
        .execute(
            &format!(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                    provider, prompt, status, {column}, resume_metadata_json)
                 VALUES ($1, $2, $3, $3, 'codex', 'fixture', 'error', $4, $5::text::jsonb)"
            ),
            &[
                &run,
                &remote,
                &fixture.session,
                &fixture.id,
                &metadata.to_string(),
            ],
        )
        .await?;
    client
        .execute(
            "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, project_id,
                session_id, agent_run_id, locator, locator_key, host_epoch)
             VALUES ($1, 'native', 'gobby', 'exited', $2, $3, $4, $5, $6,
                '{\"host_terminal_id\":\"held-slot\"}'::jsonb,
                'native:remote-hold-host:held-slot', 'remote-hold-host')",
            &[&terminal, &run.to_string(), &remote, &fixture.project, &fixture.session, &run],
        )
        .await?;
    client
        .execute(
            "UPDATE agent_runs SET terminal_id = $1 WHERE id = $2",
            &[&terminal, &run],
        )
        .await?;
    drop(client);

    let (status, body) = fixture.http_delete().await?;
    if expected_hold {
        assert_eq!(status, 409, "{body}");
        assert_eq!(fixture.row_status().await?, Some("active".into()));
        assert!(fixture.checkout.exists());
        assert!(effects.frames.lock().unwrap().is_empty());
    } else {
        assert_eq!(status, 200, "{body}");
        assert_eq!(fixture.row_status().await?, None);
        assert_eq!(effects.frames.lock().unwrap().len(), 1);
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn local_delete_obeys_existing_node_removal_lock() -> Result<()> {
    use gobby_daemon::nodes::agents::removal_lock::RemovalLock;

    let fixture = Fixture::open(Kind::Worktree).await?;
    let lock = RemovalLock::acquire(&fixture.checkout)?.context("fixture holds the node lock")?;
    let lock_name = format!(".{}.removal.lock", fixture.kind.branch());
    let lock_path = fixture
        .checkout
        .parent()
        .context("checkout parent")?
        .join(lock_name);
    assert!(lock_path.is_file(), "same per-tree lock as node removal");
    let reply = fixture
        .mcp_delete(&json!({"worktree_id": fixture.id}))
        .await;
    assert_eq!(
        reply["error_code"], "worktree_removal_in_progress",
        "native local delete must respect an existing node removal lock"
    );
    assert_eq!(reply["success"], false);
    assert_eq!(fixture.row_status().await?, Some("active".into()));
    assert!(fixture.checkout.exists());
    drop(lock);
    Ok(())
}

#[tokio::test]
async fn local_worktree_is_deleting_until_held_removal_refuses() -> Result<()> {
    let effects = RemoteEffects::new(RemoveOutcome::Dirty, true);
    let fixture = Fixture::open_with_effects(Kind::Worktree, Some(effects.clone())).await?;
    let arguments = json!({"worktree_id": fixture.id});
    let first = fixture.mcp_delete(&arguments);
    tokio::pin!(first);
    let started = tokio::select! {
        _ = effects.started.notified() => true,
        _ = &mut first => false,
        _ = tokio::time::sleep(Duration::from_secs(10)) => false,
    };
    let status = fixture.row_status().await?;
    assert_eq!(
        status,
        Some("deleting".into()),
        "local row must already be deleting while removal is held"
    );
    assert!(started, "local effect reached and held before removal");
    let second =
        tokio::time::timeout(Duration::from_secs(5), fixture.mcp_delete(&arguments)).await?;
    assert_eq!(second["error_code"], "worktree_removal_in_progress");
    effects.resume.notify_one();
    let result = first.await;
    assert_eq!(result["uncommitted_changes"], true);
    assert_eq!(result["success"], false);
    assert_eq!(fixture.row_status().await?, Some("active".into()));
    assert!(fixture.checkout.exists());
    let calls = effects.local_calls.lock().expect("captured local removals");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].path, fixture.checkout);
    assert_eq!(calls[0].mode, WorkspaceMode::Worktree);
    assert_eq!(
        calls[0].surface,
        gobby_agents::effects::LocalRemovalSurface::Mcp
    );
    Ok(())
}

#[tokio::test]
async fn local_worktree_refusal_preserves_newer_deleting_reservation() -> Result<()> {
    let effects = RemoteEffects::new(RemoveOutcome::Dirty, true);
    let fixture = Fixture::open_with_effects(Kind::Worktree, Some(effects.clone())).await?;
    let arguments = json!({"worktree_id": fixture.id});
    let old_removal = fixture.mcp_delete(&arguments);
    tokio::pin!(old_removal);
    tokio::select! {
        started = tokio::time::timeout(Duration::from_secs(10), effects.started.notified()) =>
            started.context("local removal did not reach the paused effect")?,
        result = &mut old_removal => anyhow::bail!("removal finished before the effect paused: {result}"),
    }

    tokio::time::timeout(Duration::from_secs(5), async {
        let writer = fixture.pool.get().await?;
        let reactivated = writer
            .execute(
                "UPDATE worktrees SET status = 'active' WHERE id = $1 AND status = 'deleting'",
                &[&fixture.id],
            )
            .await?;
        assert_eq!(reactivated, 1, "the old reservation must exist");
        let reserved = writer
            .execute(
                "UPDATE worktrees SET status = 'deleting', updated_at = now() \
                 WHERE id = $1 AND status = 'active'",
                &[&fixture.id],
            )
            .await?;
        assert_eq!(reserved, 1, "the new reservation must replace the old one");
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("worktree writer blocked while removal was paused")??;

    effects.resume.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(5), old_removal).await?;
    assert_eq!(result["success"], false);
    assert_eq!(result["uncommitted_changes"], true);
    assert_eq!(
        fixture.row_status().await?.as_deref(),
        Some("deleting"),
        "stale refusal restored the status of a newer reservation"
    );
    assert!(fixture.checkout.exists());
    Ok(())
}

#[tokio::test]
async fn local_worktree_removal_preserves_references_after_reservation_changes() -> Result<()> {
    let effects = RemoteEffects::new(RemoveOutcome::Removed, true);
    let fixture = Fixture::open_with_effects(Kind::Worktree, Some(effects.clone())).await?;
    let arguments = json!({"worktree_id": fixture.id});
    let deletion = fixture.mcp_delete(&arguments);
    tokio::pin!(deletion);
    tokio::select! {
        started = tokio::time::timeout(Duration::from_secs(10), effects.started.notified()) =>
            started.context("local removal did not reach the paused effect")?,
        result = &mut deletion => anyhow::bail!("removal finished before the effect paused: {result}"),
    }

    let updated =
        tokio::time::timeout(Duration::from_secs(5), async {
            let writer = fixture.pool.get().await?;
            Ok::<_, anyhow::Error>(writer
            .execute(
                "UPDATE worktrees SET status = 'active' WHERE id = $1 AND status = 'deleting'",
                &[&fixture.id],
            )
            .await?)
        })
        .await
        .context("worktree writer blocked while removal was paused")??;
    assert_eq!(updated, 1, "the writer must replace the deleting status");
    effects.resume.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(5), deletion).await?;
    assert_eq!(
        result["success"], false,
        "stale removal completed: {result}"
    );
    assert_eq!(result["error_code"], "worktree_removal_incomplete");
    assert_eq!(fixture.row_status().await?.as_deref(), Some("active"));

    let connection = fixture.pool.get().await?;
    let task = connection
        .query_one(
            "SELECT worktree_id, worktree_path FROM task_artifacts WHERE task_id = $1",
            &[&fixture.task],
        )
        .await?;
    let session = connection
        .query_one(
            "SELECT workspace_path, workspace_generation FROM sessions WHERE id = $1",
            &[&fixture.session],
        )
        .await?;
    let checkout = fixture.checkout.to_str().context("fixture checkout path")?;
    assert_eq!(task.get::<_, Option<Uuid>>(0), Some(fixture.id));
    assert_eq!(task.get::<_, Option<String>>(1).as_deref(), Some(checkout));
    assert_eq!(
        session.get::<_, Option<String>>(0).as_deref(),
        Some(checkout)
    );
    assert_eq!(session.get::<_, i32>(1), 0);
    assert!(fixture.checkout.exists());
    Ok(())
}

#[path = "remaining.rs"]
mod remaining;

#[path = "cargo_target.rs"]
mod cargo_target;

#[path = "clone_failures.rs"]
mod clone_failures;

#[path = "adoption.rs"]
mod adoption;
