//! The isolation marker of the production effects: its values, the project metadata it
//! copies, the sources it refuses, and the links a branch can plant in the new checkout.

use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::{Value, json};
use uuid::Uuid;

use super::native::{
    assert_marker_refused, branch_with, created, expected_marker, marker, marker_refusal, open,
    pin_log,
};
use super::world::{CALLER_TIP, Fixture, PROJECT, git};

/// The largest `project.json` the marker reads.
const LIMIT: usize = 1024 * 1024;

fn source_metadata(fixture: &Fixture) -> PathBuf {
    fixture.repo.join(".gobby/project.json")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_create_refuses_pending_project_recovery() -> Result<()> {
    let fixture = open().await?;
    let journal = fixture.repo.join(".gobby/.project-update-recovery");
    std::fs::create_dir(&journal)?;
    std::fs::set_permissions(&journal, std::fs::Permissions::from_mode(0o700))?;
    let pending = journal.join("pending.json");
    std::fs::write(&pending, b"{}")?;
    let candidate = json!({"id": PROJECT, "name": "pending candidate"}).to_string();
    std::fs::write(source_metadata(&fixture), &candidate)?;

    assert_marker_refused(&fixture, None, "pending project recovery").await?;
    assert_eq!(
        std::fs::read_to_string(source_metadata(&fixture))?,
        candidate
    );
    assert_eq!(std::fs::read(pending)?, b"{}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_create_records_the_new_branch_base_without_exposing_it_in_mcp() -> Result<()> {
    let fixture = open().await?;
    anyhow::ensure!(
        fixture._database.name().is_some(),
        "expected a disposable checkout create database"
    );
    let client = fixture.pool.get().await?;
    git(&fixture.repo, &["branch", "existing-seat", CALLER_TIP])?;

    let created = fixture.create(&json!({"branch_name": "seat"})).await;
    let attached = fixture
        .create(&json!({"branch_name": "existing-seat", "create_branch": false}))
        .await;
    for answer in [&created, &attached] {
        assert!(answer["result"]["worktree_id"].is_string(), "{answer}");
        assert!(
            answer["result"].get("base_commit_sha").is_none(),
            "{answer}"
        );
    }
    let rows = client
        .query(
            "SELECT branch_name, base_commit_sha FROM worktrees
             WHERE branch_name IN ('existing-seat', 'seat') ORDER BY branch_name",
            &[],
        )
        .await?;
    let actual: Vec<_> = rows
        .iter()
        .map(|row| (row.get::<_, String>(0), row.get::<_, Option<String>>(1)))
        .collect();
    assert_eq!(
        actual,
        [
            ("existing-seat".to_owned(), None),
            ("seat".to_owned(), Some(CALLER_TIP.to_owned())),
        ]
    );
    Ok(())
}

/// The marker names the source checkout, its project and the exact fork commit, and the
/// untracked project metadata is copied byte for byte, owner-only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn marker_names_its_source_and_copies_untracked_metadata() -> Result<()> {
    let fixture = open().await?;
    let bytes = format!("{{\n  \"id\": \"{PROJECT}\",  \"name\": \"kept spacing\"\n}}\n");
    std::fs::write(source_metadata(&fixture), &bytes)?;

    let checkout = created(&fixture, &json!({"branch_name": "seat"})).await?;

    assert_eq!(marker(&checkout)?, expected_marker(&fixture, CALLER_TIP));
    let copied = checkout.join(".gobby/project.json");
    assert_eq!(std::fs::read_to_string(&copied)?, bytes);
    assert_eq!(
        std::fs::symlink_metadata(&copied)?.permissions().mode() & 0o777,
        0o600
    );
    Ok(())
}

/// A `project.json` the branch tracks keeps its own bytes, and the marker is still written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tracked_metadata_is_left_alone() -> Result<()> {
    let fixture = open().await?;
    let tracked = format!("{{\"id\": \"{PROJECT}\", \"name\": \"tracked\"}}\n");
    let tip = branch_with(&fixture, "tracked-metadata", |stage| {
        std::fs::create_dir(stage.join(".gobby"))?;
        std::fs::write(stage.join(".gobby/project.json"), &tracked)?;
        Ok(())
    })?;

    let checkout = created(
        &fixture,
        &json!({"branch_name": "seat", "base_branch": "tracked-metadata"}),
    )
    .await?;

    assert_eq!(marker(&checkout)?, expected_marker(&fixture, &tip));
    assert_eq!(
        std::fs::read_to_string(checkout.join(".gobby/project.json"))?,
        tracked
    );
    Ok(())
}

/// A dangling `project.json` link the branch tracks is replaced by the copy; the place it
/// points to is never created.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dangling_metadata_link_is_replaced() -> Result<()> {
    let fixture = open().await?;
    let absent = fixture.root.join("absent.json");
    branch_with(&fixture, "dangling-metadata", |stage| {
        std::fs::create_dir(stage.join(".gobby"))?;
        symlink(&absent, stage.join(".gobby/project.json"))?;
        Ok(())
    })?;

    let checkout = created(
        &fixture,
        &json!({"branch_name": "seat", "base_branch": "dangling-metadata"}),
    )
    .await?;

    let copied = checkout.join(".gobby/project.json");
    assert!(
        std::fs::symlink_metadata(&copied)?.file_type().is_file(),
        "the link is replaced by a regular file"
    );
    assert_eq!(
        std::fs::read(&copied)?,
        std::fs::read(source_metadata(&fixture))?
    );
    assert!(!absent.exists());
    Ok(())
}

/// A source checkout with no project metadata gets no marker, and the create succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn source_without_metadata_writes_nothing() -> Result<()> {
    let fixture = open().await?;
    std::fs::remove_file(source_metadata(&fixture))?;
    let checkout = created(&fixture, &json!({"branch_name": "seat"})).await?;
    assert!(checkout.join(".git").exists());
    assert!(!checkout.join(".gobby").exists());
    Ok(())
}

/// Source metadata that is not a JSON object naming the admitted project fails the create.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn source_metadata_must_name_the_admitted_project() -> Result<()> {
    let fixture = open().await?;
    for (label, contents) in [
        ("invalid JSON", "{\"id\": ".to_owned()),
        ("not an object", "[]".to_owned()),
        ("no id", json!({"name": "unnamed"}).to_string()),
        ("empty id", json!({"id": ""}).to_string()),
        ("numeric id", json!({"id": 7}).to_string()),
        (
            "another project's id",
            json!({"id": Uuid::from_u128(7)}).to_string(),
        ),
    ] {
        std::fs::write(source_metadata(&fixture), contents)?;
        assert_marker_refused(&fixture, None, label).await?;
    }
    Ok(())
}

/// Source metadata linked to a file outside the source checkout is refused, even when that
/// file is valid, and its content is not in the answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn source_metadata_linked_outside_is_refused() -> Result<()> {
    let fixture = open().await?;
    let outside = fixture.root.join("outside.json");
    std::fs::write(
        &outside,
        json!({"id": PROJECT, "name": "outside-content"}).to_string(),
    )?;
    std::fs::remove_file(source_metadata(&fixture))?;
    symlink(&outside, source_metadata(&fixture))?;
    // The whole answer is compared, so nothing of the file can be in it.
    assert_marker_refused(&fixture, None, "linked outside").await
}

/// Source metadata that is a FIFO is refused without waiting for a writer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn source_metadata_fifo_is_refused() -> Result<()> {
    let fixture = open().await?;
    std::fs::remove_file(source_metadata(&fixture))?;
    let made = std::process::Command::new("mkfifo")
        .arg(source_metadata(&fixture))
        .status()?;
    anyhow::ensure!(made.success(), "mkfifo: {made}");
    assert_marker_refused(&fixture, None, "FIFO").await
}

/// Valid source metadata is read up to the size limit and refused one byte over it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn source_metadata_is_bounded() -> Result<()> {
    let fixture = open().await?;
    let padded = |size: usize| {
        let metadata = json!({"id": PROJECT}).to_string();
        let padding = " ".repeat(size - metadata.len());
        metadata + &padding
    };
    std::fs::write(source_metadata(&fixture), padded(LIMIT + 1))?;
    assert_marker_refused(&fixture, None, "one byte over").await?;

    std::fs::write(source_metadata(&fixture), padded(LIMIT))?;
    let checkout = created(&fixture, &json!({"branch_name": "seat"})).await?;
    assert_eq!(marker(&checkout)?, expected_marker(&fixture, CALLER_TIP));
    Ok(())
}

/// Source metadata linked to another file of the source checkout is accepted, and the copy
/// is a regular file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn source_metadata_linked_inside_is_accepted() -> Result<()> {
    let fixture = open().await?;
    let shared = fixture.repo.join(".gobby/shared.json");
    std::fs::rename(source_metadata(&fixture), &shared)?;
    symlink("shared.json", source_metadata(&fixture))?;

    let checkout = created(&fixture, &json!({"branch_name": "seat"})).await?;

    assert_eq!(marker(&checkout)?, expected_marker(&fixture, CALLER_TIP));
    let copied = checkout.join(".gobby/project.json");
    assert!(std::fs::symlink_metadata(&copied)?.file_type().is_file());
    assert_eq!(std::fs::read(&copied)?, std::fs::read(&shared)?);
    Ok(())
}

/// A branch that tracks `.gobby` as a link, to a place outside the checkout or inside it,
/// fails the create, and nothing is written outside.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn linked_gobby_folder_is_refused() -> Result<()> {
    let fixture = open().await?;
    let outside = fixture.root.join("outside");
    std::fs::create_dir(&outside)?;
    branch_with(&fixture, "gobby-outside", |stage| {
        Ok(symlink(&outside, stage.join(".gobby"))?)
    })?;
    branch_with(&fixture, "gobby-inside", |stage| {
        std::fs::create_dir(stage.join("inside"))?;
        std::fs::write(stage.join("inside/kept.txt"), b"kept\n")?;
        Ok(symlink("inside", stage.join(".gobby"))?)
    })?;
    for base in ["gobby-outside", "gobby-inside"] {
        assert_marker_refused(&fixture, Some(base), base).await?;
        assert_eq!(
            std::fs::read_dir(&outside)?.count(),
            0,
            "{base}: nothing is written outside the checkout"
        );
    }
    Ok(())
}

/// A branch that tracks `isolation.json` as a link gets a regular marker in its place; the
/// file it points to, inside or outside the checkout, is unchanged or still absent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn linked_marker_is_replaced() -> Result<()> {
    let fixture = open().await?;
    let outside = fixture.root.join("outside.txt");
    std::fs::write(&outside, b"outside\n")?;
    for (name, target) in [
        ("marker-outside", outside.as_path()),
        ("marker-inside", Path::new("../tracked.txt")),
        ("marker-dangling", Path::new("missing.json")),
    ] {
        let tip = branch_with(&fixture, name, |stage| {
            std::fs::create_dir(stage.join(".gobby"))?;
            Ok(symlink(target, stage.join(".gobby/isolation.json"))?)
        })?;
        let checkout = created(
            &fixture,
            &json!({"branch_name": format!("{name}-seat"), "base_branch": name}),
        )
        .await?;
        assert_eq!(
            marker(&checkout)?,
            expected_marker(&fixture, &tip),
            "{name}"
        );
        assert_eq!(std::fs::read(&outside)?, b"outside\n", "{name}");
        assert_eq!(
            std::fs::read(checkout.join("tracked.txt"))?,
            b"caller base\n",
            "{name}"
        );
        assert!(!checkout.join(".gobby/missing.json").exists(), "{name}");
    }
    Ok(())
}

/// A marker failure on a reused branch removes the checkout and the row, and keeps the
/// branch at its tip.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn marker_failure_keeps_a_reused_branch() -> Result<()> {
    let fixture = open().await?;
    tokio::task::block_in_place(|| git(&fixture.repo, &["branch", "reused", "caller"]))?;
    std::fs::write(source_metadata(&fixture), "[]")?;
    let before = fixture.snapshot().await?;
    let checkout = fixture.default_path("reused");

    let answer: Value = fixture
        .create(&json!({"branch_name": "reused", "create_branch": false}))
        .await;

    assert_eq!(answer, marker_refusal(&checkout));
    assert_eq!(pin_log(&fixture), None);
    assert!(!checkout.exists());
    assert_eq!(fixture.branch_tip("reused")?.as_deref(), Some(CALLER_TIP));
    assert_eq!(fixture.snapshot().await?, before);
    Ok(())
}
