//! The Cargo target link of the production effects. It never fails a create: whatever it
//! will not touch is skipped, and the isolation marker is still written.

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::json;

use super::native::{branch_with, created, expected_marker, marker, open};
use super::world::{Fixture, PROJECT, git, sha256_hex};

/// A fixture whose branch `cargo` tracks a `Cargo.toml`, with that branch's tip.
async fn open_cargo() -> Result<(Fixture, String)> {
    let fixture = open().await?;
    let tip = branch_with(&fixture, "cargo", |stage| {
        Ok(std::fs::write(stage.join("Cargo.toml"), b"[workspace]\n")?)
    })?;
    Ok((fixture, tip))
}

async fn create_cargo(fixture: &Fixture, branch: &str) -> Result<PathBuf> {
    created(
        fixture,
        &json!({"branch_name": branch, "base_branch": "cargo"}),
    )
    .await
}

/// The target folder of `checkout` under the default build root, `<home>/cache`.
fn target_folder(fixture: &Fixture, checkout: &Path) -> PathBuf {
    let name = checkout
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let digest = sha256_hex(checkout.as_os_str().as_encoded_bytes());
    fixture
        .home
        .join("cache/cargo-target-v2")
        .join(PROJECT.to_string())
        .join(format!("{name}-{}", &digest[..16]))
}

fn exclude_file(fixture: &Fixture) -> PathBuf {
    fixture.repo.join(".git/info/exclude")
}

/// Whether anything, a dangling link included, is at `path`.
fn present(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// A checkout with a `Cargo.toml` gets a `target` link to its own folder under the build
/// root, an owner file naming it there, and an exclude line that hides the link from Git.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cargo_checkout_gets_its_own_target() -> Result<()> {
    let (fixture, _) = open_cargo().await?;
    let checkout = create_cargo(&fixture, "seat").await?;

    let folder = target_folder(&fixture, &checkout);
    let link = checkout.join("target");
    anyhow::ensure!(present(&link), "no target link at {}", link.display());
    assert_eq!(std::fs::read_link(&link)?, folder);
    assert_eq!(
        Some(std::fs::read_to_string(folder.join(".gobby-checkout"))?.as_str()),
        checkout.to_str()
    );
    assert_eq!(
        std::fs::read_to_string(exclude_file(&fixture))?,
        ".gobby/\n/target\n"
    );
    let status = tokio::task::block_in_place(|| {
        git(
            &checkout,
            &["status", "--porcelain=v1", "--untracked-files=all"],
        )
    })?;
    assert_eq!(status, "");
    Ok(())
}

/// A linked cache folder, an owner file naming another checkout, and an owner file that is
/// a link each leave the checkout without a `target`. The create still succeeds, and
/// nothing is written through a link.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsafe_target_folder_is_skipped() -> Result<()> {
    for case in ["linked cache", "foreign owner", "linked owner"] {
        let (fixture, tip) = open_cargo().await?;
        let outside = fixture.root.join("outside");
        std::fs::create_dir(&outside)?;
        let expected = fixture.default_path("seat");
        let folder = target_folder(&fixture, &expected);
        let owner = folder.join(".gobby-checkout");
        // The linked owner file holds the right path, so only the link refuses it.
        let outside_owner = fixture.root.join("owner.txt");
        std::fs::write(&outside_owner, expected.as_os_str().as_encoded_bytes())?;
        match case {
            "linked cache" => {
                std::fs::create_dir(fixture.home.join("cache"))?;
                symlink(&outside, fixture.home.join("cache/cargo-target-v2"))?;
            }
            "foreign owner" => {
                std::fs::create_dir_all(&folder)?;
                std::fs::write(&owner, b"/another/checkout")?;
            }
            _ => {
                std::fs::create_dir_all(&folder)?;
                symlink(&outside_owner, &owner)?;
            }
        }

        let checkout = create_cargo(&fixture, "seat").await?;

        assert_eq!(checkout, expected, "{case}");
        assert_eq!(
            marker(&checkout)?,
            expected_marker(&fixture, &tip),
            "{case}"
        );
        assert!(!present(&checkout.join("target")), "{case}: no target link");
        assert_eq!(std::fs::read_dir(&outside)?.count(), 0, "{case}");
        assert_eq!(
            std::fs::read(&outside_owner)?,
            expected.as_os_str().as_encoded_bytes(),
            "{case}"
        );
        if case == "foreign owner" {
            assert_eq!(std::fs::read(&owner)?, b"/another/checkout");
        }
    }
    Ok(())
}

/// A `target` folder the branch tracks is left as it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn existing_target_is_left_alone() -> Result<()> {
    let fixture = open().await?;
    let tip = branch_with(&fixture, "with-target", |stage| {
        std::fs::write(stage.join("Cargo.toml"), b"[workspace]\n")?;
        std::fs::create_dir(stage.join("target"))?;
        Ok(std::fs::write(stage.join("target/kept.txt"), b"kept\n")?)
    })?;
    let checkout = created(
        &fixture,
        &json!({"branch_name": "seat", "base_branch": "with-target"}),
    )
    .await?;
    assert_eq!(marker(&checkout)?, expected_marker(&fixture, &tip));
    let target = checkout.join("target");
    assert!(std::fs::symlink_metadata(&target)?.file_type().is_dir());
    assert_eq!(std::fs::read(target.join("kept.txt"))?, b"kept\n");
    Ok(())
}

/// A checkout without a `Cargo.toml` gets no link, no cache folder and no exclude line.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkout_without_cargo_gets_no_target() -> Result<()> {
    let fixture = open().await?;
    let checkout = created(&fixture, &json!({"branch_name": "seat"})).await?;
    assert!(!present(&checkout.join("target")));
    assert!(!present(&fixture.home.join("cache/cargo-target-v2")));
    assert_eq!(
        std::fs::read_to_string(exclude_file(&fixture))?,
        ".gobby/\n"
    );
    Ok(())
}

/// An unterminated last exclude line stays a line of its own, and a second create adds no
/// second `/target`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exclude_line_is_appended_once() -> Result<()> {
    let (fixture, _) = open_cargo().await?;
    std::fs::write(exclude_file(&fixture), b".gobby/\n*.local")?;
    for branch in ["seat", "second-seat"] {
        let checkout = create_cargo(&fixture, branch).await?;
        assert_eq!(
            std::fs::read_to_string(exclude_file(&fixture))?,
            ".gobby/\n*.local\n/target\n",
            "{branch}"
        );
        assert!(present(&checkout.join("target")), "{branch}");
    }
    Ok(())
}

/// An `info/exclude` that is a link is skipped: the file it points to is unchanged, and the
/// checkout still gets its target.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn linked_exclude_file_is_not_written() -> Result<()> {
    let (fixture, _) = open_cargo().await?;
    let outside = fixture.root.join("outside-exclude");
    std::fs::rename(exclude_file(&fixture), &outside)?;
    symlink(&outside, exclude_file(&fixture))?;
    let checkout = create_cargo(&fixture, "seat").await?;
    assert!(
        present(&checkout.join("target")),
        "the target link is still made"
    );
    assert_eq!(std::fs::read_to_string(&outside)?, ".gobby/\n");
    Ok(())
}
