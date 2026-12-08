use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request};
use gobby_agents::CheckoutsFamily;
use gobby_core::admission::{Admission, Caller};
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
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
    pub id: Uuid,
    pub source: PathBuf,
    pub checkout: PathBuf,
    _home: TempDir,
    _database: RunDatabase,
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
        let fixture = tokio::task::spawn_blocking(move || Self::prepare(kind)).await??;
        <CheckoutsFamily as RouteFamily<()>>::start(&fixture.family, &fixture.context).await?;
        // Keep the fixture's family and DB owned together for the full request.
        Ok(fixture)
    }

    fn prepare(kind: Kind) -> Result<Self> {
        let database =
            crate::fixture_database::ready_database().context("isolated AG-4 test hub")?;
        let home = tempfile::tempdir()?;
        let project = Uuid::new_v4();
        let machine = Uuid::new_v4();
        let owner = Uuid::new_v4();
        let id = Uuid::new_v4();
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
            }
            Kind::Clone => {
                db.execute(
                    "INSERT INTO clones(id, project_id, machine_id, branch_name, clone_path, remote_url) VALUES ($1, $2, $3, $4, $5, $6)",
                    &[&id, &project, &machine, &kind.branch(), &checkout_text, &source_text],
                )?;
            }
        }
        drop(db);
        let pool = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-ag4-delete-fixture".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?);
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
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
            extensions: Extensions::new(),
        });
        Ok(Self {
            family: CheckoutsFamily::new(),
            context,
            pool,
            project,
            machine,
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
    fixture.assert_deleted().await
}

#[tokio::test]
async fn recorded_http_worktree_deletes_row_and_git_state() -> Result<()> {
    assert_http_delete(Kind::Worktree, WORKTREE_HTTP).await
}

#[tokio::test]
async fn recorded_http_clone_deletes_row_and_local_tree() -> Result<()> {
    assert_http_delete(Kind::Clone, CLONE_HTTP).await
}
