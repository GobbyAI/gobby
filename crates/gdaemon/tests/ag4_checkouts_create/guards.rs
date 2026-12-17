//! What an MCP create refuses before any Git command: a confined browser, and an explicit
//! `project_path` that is not a registered checkout of its project on this machine. Git
//! always runs in the project's own checkout, never in a worktree named by the path.

use std::path::Path;

use anyhow::{Context, Result};
use gobby_agents::mcp::{VerifiedCurrentSession, call_with_session};
use gobby_core::admission::{Caller, Confinement};
use gobby_core::domain_error::DomainErrorClass;
use serde_json::{Value, json};
use uuid::Uuid;

use super::world::{
    BASE, CALLER_TIP, Call, Fixture, MACHINE, OWNER, PARENT, PROJECT, WORKTREE, git, refusal,
    repository_state,
};

fn text(path: &Path) -> Result<&str> {
    path.to_str().context("fixture path")
}

/// Give `directory` a marker naming `project`.
fn write_marker(directory: &Path, project: Uuid) -> Result<()> {
    std::fs::create_dir_all(directory.join(".gobby"))?;
    std::fs::write(
        directory.join(".gobby/project.json"),
        json!({"id": project}).to_string(),
    )?;
    Ok(())
}

fn not_registered(path: &str) -> Value {
    refusal(
        &format!("Project path is not a registered checkout on this machine: {path}"),
        "project_path_not_registered",
    )
}

/// A create from `path` must answer `expected`, with no effect, Git change or row.
async fn assert_refused(fixture: &Fixture, path: &str, expected: &Value) -> Result<()> {
    let before = fixture.snapshot().await?;
    let answer = fixture
        .create(&json!({"branch_name": "seat", "project_path": path}))
        .await;
    assert_eq!(&answer, expected, "{path}");
    assert_eq!(fixture.calls(), Vec::new(), "{path}");
    assert_eq!(fixture.snapshot().await?, before, "{path}");
    Ok(())
}

/// A browser confined to the project, owned by this machine's owner, may not create.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn confined_browser_is_refused() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    let before = fixture.snapshot().await?;
    let caller = Caller::BrowserConfined(Confinement {
        user_id: OWNER.to_string(),
        project_id: PROJECT.to_string(),
        session_id: Some(PARENT.to_string()),
        run_id: None,
        expires_at: i64::MAX,
    });
    let answer = call_with_session(
        &fixture.context,
        PROJECT,
        &caller,
        VerifiedCurrentSession::from_verified_dispatch(PARENT),
        "gobby-worktrees",
        "create_worktree",
        &json!({"branch_name": "seat"}),
    )
    .await;
    let refused = match answer {
        Err(refused) => refused,
        Ok(value) => anyhow::bail!("a confined browser created a worktree: {value}"),
    };
    assert_eq!(refused.class(), DomainErrorClass::Forbidden);
    assert_eq!(refused.message(), "Checkout create is not permitted");
    assert_eq!(fixture.calls(), Vec::new());
    assert_eq!(fixture.snapshot().await?, before);
    Ok(())
}

/// A marker alone does not make a folder a checkout: a plain folder, a repository of its
/// own, a clone, and a worktree whose marker names another project are all refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unregistered_project_path_is_refused() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    let plain = fixture.root.join("plain");
    let repository = fixture.root.join("repository");
    let clone = fixture
        .home
        .join("clones")
        .join(super::world::PROJECT_HOME)
        .join("existing-clone");
    std::fs::create_dir(&repository)?;
    tokio::task::block_in_place(|| -> Result<()> {
        git(&repository, &["init", "--initial-branch=main"])?;
        std::fs::write(repository.join("tracked.txt"), b"not registered\n")?;
        git(&repository, &["add", "tracked.txt"])?;
        git(&repository, &["commit", "-m", "Unregistered"])?;
        Ok(())
    })?;
    // Reading a marker leaves a lock file beside it; hide `.gobby` from the status compared.
    for directory in [&repository, &clone] {
        std::fs::write(directory.join(".git/info/exclude"), b".gobby/\n")?;
    }
    for directory in [&plain, &repository, &clone] {
        write_marker(directory, PROJECT)?;
    }
    write_marker(&fixture.existing_worktree, Uuid::from_u128(7))?;
    let state = |fixture: &Fixture| {
        tokio::task::block_in_place(|| repository_state(&repository, &fixture.root))
    };
    let before = state(&fixture)?;
    for directory in [&plain, &repository, &clone, &fixture.existing_worktree] {
        let path = text(directory)?;
        assert_refused(&fixture, path, &not_registered(path)).await?;
    }
    assert_eq!(state(&fixture)?, before);
    Ok(())
}

/// The registered checkout and a folder below it create as a call without `project_path`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registered_checkout_and_its_folders_are_accepted() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    let nested = fixture.repo.join("nested");
    std::fs::create_dir(&nested)?;
    let mut expected = Vec::new();
    for (branch, directory) in [("from-root", &fixture.repo), ("from-folder", &nested)] {
        let answer = fixture
            .create(&json!({"branch_name": branch, "project_path": text(directory)?}))
            .await;
        let checkout = fixture.default_path(branch);
        assert_eq!(
            answer["result"]["worktree_path"],
            json!(checkout),
            "{answer}"
        );
        expected.push(Call::Marker {
            project: PROJECT,
            source: fixture.repo.clone(),
            checkout: checkout.clone(),
            base_commit: CALLER_TIP.into(),
        });
        expected.push(Call::Pin { checkout });
    }
    assert_eq!(fixture.calls(), expected);
    Ok(())
}

async fn create_from_worktree(fixture: &Fixture) -> Result<Value> {
    Ok(fixture
        .create(&json!({
            "branch_name": "seat",
            "project_path": text(&fixture.existing_worktree)?,
        }))
        .await)
}

/// A create from a registered worktree forks from the branch its row records and is
/// otherwise the project checkout's: its source and its default path come from there.
async fn assert_created_from_worktree(fixture: &Fixture, answer: &Value) -> Result<()> {
    let checkout = fixture.default_path("seat");
    assert_eq!(
        answer["result"]["worktree_path"],
        json!(checkout),
        "{answer}"
    );
    assert_eq!(
        fixture.calls(),
        [
            Call::Marker {
                project: PROJECT,
                source: fixture.repo.clone(),
                checkout: checkout.clone(),
                base_commit: BASE.into(),
            },
            Call::Pin { checkout },
        ]
    );
    assert_eq!(fixture.branch_tip("seat")?.as_deref(), Some(BASE));
    let rows = fixture.rows().await?;
    let row = rows["worktrees"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|row| row["branch_name"] == "seat")
        .context("the created row")?;
    assert_eq!(row["base_branch"], "existing-worktree");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registered_worktree_supplies_only_the_base() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    write_marker(&fixture.existing_worktree, PROJECT)?;
    let answer = create_from_worktree(&fixture).await?;
    assert_created_from_worktree(&fixture, &answer).await
}

/// A registered worktree whose `.git` file was rewritten to name another repository: Git
/// is directed at the project's checkout, and the other repository gains nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn redirected_worktree_never_becomes_the_repository() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    write_marker(&fixture.existing_worktree, PROJECT)?;
    let other = fixture.root.join("other");
    std::fs::create_dir(&other)?;
    tokio::task::block_in_place(|| -> Result<()> {
        git(&other, &["init", "--initial-branch=elsewhere"])?;
        std::fs::write(other.join("tracked.txt"), b"another repository\n")?;
        git(&other, &["add", "tracked.txt"])?;
        git(&other, &["commit", "-m", "Elsewhere"])?;
        Ok(())
    })?;
    std::fs::write(
        fixture.existing_worktree.join(".git"),
        format!("gitdir: {}\n", other.join(".git").display()),
    )?;
    let state =
        |fixture: &Fixture| tokio::task::block_in_place(|| repository_state(&other, &fixture.root));
    let before = state(&fixture)?;

    let answer = create_from_worktree(&fixture).await?;

    // The recorded marker source is the directory the create gave Git.
    let sources: Vec<_> = fixture
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::Marker { source, .. } => Some(source),
            Call::Pin { .. } => None,
        })
        .collect();
    assert_eq!(sources, [fixture.repo.as_path()], "{answer}");
    assert_eq!(state(&fixture)?, before);
    assert_created_from_worktree(&fixture, &answer).await
}

/// A registered worktree of a project with no checkout on this machine has no repository
/// to create from, so the path is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_without_a_project_checkout_is_refused() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    write_marker(&fixture.existing_worktree, PROJECT)?;
    fixture
        .execute(
            "DELETE FROM project_checkouts WHERE machine_id = $1 AND project_id = $2",
            &[&MACHINE, &PROJECT],
        )
        .await?;
    let path = text(&fixture.existing_worktree)?;
    assert_refused(&fixture, path, &not_registered(path)).await
}

/// A worktree row that records no branch supplies no base: the caller must name one, and
/// the project checkout's HEAD is never used in its place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_without_a_recorded_branch_needs_a_base() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    write_marker(&fixture.existing_worktree, PROJECT)?;
    fixture
        .execute(
            "UPDATE worktrees SET branch_name = NULL WHERE id = $1",
            &[&WORKTREE],
        )
        .await?;
    assert_refused(
        &fixture,
        text(&fixture.existing_worktree)?,
        &refusal(
            "Detached HEAD requires an explicit base branch; retry with base_branch.",
            "detached_head_requires_base",
        ),
    )
    .await
}
