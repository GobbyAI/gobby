//! The comms message retention steps replay the recorded vectors
//! (`tests/contracts/comms/retention_vectors.json`): the `store` vectors of
//! `LocalCommunicationsStore.delete_messages_before` over an isolated run database, and the
//! `delete_paths` vector of `AttachmentManager.delete_paths` over a scratch directory. The
//! `loop` vectors belong to the cleanup row's driver and the `cleanup_old` vector to
//! COMMS-2's old-attachments step; neither is replayed here.

#[path = "common/captures.rs"]
mod captures;
#[path = "common/hub.rs"]
mod hub;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use gobby_comms::retention::{self, BATCH_LIMIT};
use hub::Fixture;
use serde_json::Value;
use uuid::Uuid;

const VECTORS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/comms/retention_vectors.json"
);

/// The machine the store deletes for, and the other machine a vector's `remote`
/// attachment belongs to.
const LOCAL_MACHINE: &str = "7c1d2e3f-0000-4000-8000-0000000000d1";
const REMOTE_MACHINE: &str = "7c1d2e3f-0000-4000-8000-0000000000d2";
const CHANNEL: &str = "7c1d2e3f-0000-4000-8000-0000000000d3";

const RETENTION_PARENTS: &str = "
INSERT INTO users (id, email, name, password_hash)
VALUES ('7c1d2e3f-0000-4000-8000-0000000000d0', 'comms-retention@test.local', 'test', 'x');
INSERT INTO machines (id, hostname, owner_user_id) VALUES
    ('7c1d2e3f-0000-4000-8000-0000000000d1', 'comms-retention-local',
     '7c1d2e3f-0000-4000-8000-0000000000d0'),
    ('7c1d2e3f-0000-4000-8000-0000000000d2', 'comms-retention-remote',
     '7c1d2e3f-0000-4000-8000-0000000000d0');
INSERT INTO comms_channels (id, channel_type, name)
VALUES ('7c1d2e3f-0000-4000-8000-0000000000d3', 'slack', 'comms-retention');
";

fn vectors(kind: &str) -> Result<Vec<Value>> {
    let text = std::fs::read_to_string(VECTORS).context("read the retention vectors")?;
    let all: Value = serde_json::from_str(&text)?;
    Ok(all["vectors"]
        .as_array()
        .context("the vectors list")?
        .iter()
        .filter(|vector| vector["kind"] == kind)
        .cloned()
        .collect())
}

/// Every `store` vector: the deleted count, the returned local paths, and the messages and
/// attachments left behind, by label.
#[tokio::test]
async fn store_vectors_replay() -> Result<()> {
    let store = vectors("store")?;
    assert_eq!(store.len(), 3, "three recorded store vectors");
    for vector in store {
        let Some(db) = Fixture::open().await? else {
            return Ok(());
        };
        let name = vector["name"].as_str().context("vector name")?;
        let input = &vector["input"];
        let observed = &vector["observed"];
        db.client.batch_execute(RETENTION_PARENTS).await?;
        let labels = plant(&db, input).await?;
        let cutoff: DateTime<Utc> = input["cutoff"]
            .as_str()
            .context("cutoff")?
            .parse()
            .context("parse the cutoff")?;
        let limit = input["limit"].as_i64().context("limit")?;
        assert_eq!(
            limit, BATCH_LIMIT,
            "{name}: recorded with Python's batch limit"
        );

        let (deleted, mut paths) = retention::delete_messages_before(
            &db.pool,
            cutoff,
            limit,
            Uuid::parse_str(LOCAL_MACHINE)?,
        )
        .await
        .with_context(|| format!("{name}: delete"))?;

        assert_eq!(
            Some(deleted),
            observed["deleted_count"].as_u64(),
            "{name}: deleted count"
        );
        paths.sort();
        assert_eq!(paths, strings(&observed["local_paths"])?, "{name}: paths");
        assert_eq!(
            remaining(&db, "comms_messages", &labels).await?,
            strings(&observed["remaining_messages"])?,
            "{name}: remaining messages"
        );
        assert_eq!(
            remaining(&db, "comms_attachments", &labels).await?,
            strings(&observed["remaining_attachments"])?,
            "{name}: remaining attachments"
        );
    }
    Ok(())
}

/// Plants each vector message and its attachments; returns each row id's label.
async fn plant(db: &Fixture, input: &Value) -> Result<HashMap<Uuid, String>> {
    let mut labels = HashMap::new();
    for message in input["messages"].as_array().context("messages")? {
        let id = Uuid::new_v4();
        let created: DateTime<Utc> = message["created_at"]
            .as_str()
            .context("created_at")?
            .parse()?;
        db.client
            .execute(
                "INSERT INTO comms_messages (id, channel_id, direction, content, created_at) \
                 VALUES ($1, $2::text::uuid, $3, 'retained?', $4)",
                &[
                    &id,
                    &CHANNEL,
                    &message["direction"].as_str().context("direction")?,
                    &created,
                ],
            )
            .await
            .context("plant a message")?;
        labels.insert(id, label(message)?);
        for attachment in message["attachments"].as_array().context("attachments")? {
            let attachment_id = Uuid::new_v4();
            let machine = match attachment["machine"].as_str() {
                Some("local") => LOCAL_MACHINE,
                Some("remote") => REMOTE_MACHINE,
                other => bail!("unknown attachment machine {other:?}"),
            };
            db.client
                .execute(
                    "INSERT INTO comms_attachments \
                       (id, machine_id, message_id, filename, local_path) \
                     VALUES ($1, $2::text::uuid, $3, 'file.txt', $4)",
                    &[
                        &attachment_id,
                        &machine,
                        &id,
                        &attachment["local_path"].as_str(),
                    ],
                )
                .await
                .context("plant an attachment")?;
            labels.insert(attachment_id, label(attachment)?);
        }
    }
    Ok(labels)
}

fn label(row: &Value) -> Result<String> {
    Ok(row["label"].as_str().context("label")?.to_owned())
}

async fn remaining(
    db: &Fixture,
    table: &str,
    labels: &HashMap<Uuid, String>,
) -> Result<Vec<String>> {
    let rows = db
        .client
        .query(&format!("SELECT id FROM {table}"), &[])
        .await?;
    let mut left = rows
        .iter()
        .map(|row| {
            let id: Uuid = row.get(0);
            labels.get(&id).cloned().context("a planted row")
        })
        .collect::<Result<Vec<_>>>()?;
    left.sort();
    Ok(left)
}

fn strings(value: &Value) -> Result<Vec<String>> {
    let mut list = value
        .as_array()
        .context("a string list")?
        .iter()
        .map(|item| item.as_str().map(str::to_owned).context("a string"))
        .collect::<Result<Vec<_>>>()?;
    list.sort();
    Ok(list)
}

/// A fresh scratch root with a `storage` directory, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Result<Self> {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let root = std::env::temp_dir().join(format!(
            "gcomms-retention-{name}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(root.join("storage"))?;
        Ok(Self(root))
    }

    fn storage(&self) -> PathBuf {
        self.0.join("storage")
    }

    fn write(&self, relative: &str) -> Result<PathBuf> {
        let path = self.0.join(relative);
        std::fs::create_dir_all(path.parent().context("a parent")?)?;
        std::fs::write(&path, b"attachment")?;
        Ok(path)
    }

    fn arg(&self, relative: &str) -> String {
        self.0.join(relative).to_string_lossy().into_owned()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The recorded `delete_paths` vector: the file in the storage directory goes, the one
/// outside stays, and the count names only the first.
#[test]
fn delete_paths_vector_replays() -> Result<()> {
    let files = vectors("files")?;
    let vector = files
        .iter()
        .find(|vector| vector["input"]["op"] == "delete_paths")
        .context("the delete_paths vector")?;
    let scratch = Scratch::new("vector")?;
    for file in vector["input"]["files"].as_array().context("files")? {
        scratch.write(file["path"].as_str().context("path")?)?;
    }
    let paths = vector["input"]["paths"]
        .as_array()
        .context("paths")?
        .iter()
        .map(|path| {
            path.as_str()
                .map(|path| scratch.arg(path))
                .context("a path")
        })
        .collect::<Result<Vec<_>>>()?;

    let removed = retention::delete_paths(&scratch.storage(), &paths);

    assert_eq!(
        Some(removed as u64),
        vector["observed"]["removed"].as_u64(),
        "removed count"
    );
    let mut left = Vec::new();
    for file in vector["input"]["files"].as_array().context("files")? {
        let relative = file["path"].as_str().context("path")?;
        if scratch.0.join(relative).exists() {
            left.push(relative.to_owned());
        }
    }
    assert_eq!(left, strings(&vector["observed"]["remaining_files"])?);
    Ok(())
}

/// Python resolves each path without requiring it to exist and unlinks with
/// `missing_ok=True`, so a stored path whose file is already gone still counts.
#[test]
fn a_missing_file_in_the_storage_directory_counts_as_removed() -> Result<()> {
    let scratch = Scratch::new("missing")?;
    let removed = retention::delete_paths(&scratch.storage(), &[scratch.arg("storage/gone.txt")]);
    assert_eq!(removed, 1);
    Ok(())
}

/// The storage directory itself, a `..` escape and a symlink whose target lies outside are
/// all skipped, and nothing outside the directory is touched.
#[cfg(unix)]
#[test]
fn paths_that_resolve_outside_the_storage_directory_are_skipped() -> Result<()> {
    let scratch = Scratch::new("escape")?;
    let outside = scratch.write("outside/secret.txt")?;
    let link = scratch.storage().join("link.txt");
    std::os::unix::fs::symlink(&outside, &link)?;
    let kept = scratch.write("storage/kept.txt")?;

    let removed = retention::delete_paths(
        &scratch.storage(),
        &[
            scratch.arg("storage"),
            scratch.arg("storage/../outside/secret.txt"),
            link.to_string_lossy().into_owned(),
        ],
    );

    assert_eq!(removed, 0);
    assert!(outside.exists(), "the file outside survives");
    assert!(link.symlink_metadata().is_ok(), "the link itself survives");
    assert!(kept.exists());
    assert!(scratch.storage().is_dir());
    Ok(())
}

/// A file in a subdirectory of storage is removed, and the subdirectory stays. The scratch
/// root sits under the system temp directory, which on macOS is itself reached through a
/// symlink, so this also pins that both sides are compared resolved.
#[test]
fn a_path_inside_the_storage_directory_is_removed() -> Result<()> {
    let scratch = Scratch::new("inside")?;
    let stored = scratch.write("storage/nested/stored.txt")?;
    let removed = retention::delete_paths(
        &scratch.storage(),
        &[scratch.arg("storage/nested/stored.txt")],
    );
    assert_eq!(removed, 1);
    assert!(!stored.exists());
    assert!(Path::new(&scratch.storage()).join("nested").is_dir());
    Ok(())
}

/// Named difference (coordinator ruling on order 4868): Python's `AttachmentManager()`
/// creates the storage directory at construction; the native step never creates it. A
/// stored path under a missing storage directory still resolves inside it and counts as
/// removed, as Python's `missing_ok` unlink does, and the directory stays absent.
#[test]
fn a_missing_storage_directory_is_not_created() -> Result<()> {
    let scratch = Scratch::new("absent")?;
    std::fs::remove_dir(scratch.storage())?;
    let removed = retention::delete_paths(&scratch.storage(), &[scratch.arg("storage/gone.txt")]);
    assert_eq!(removed, 1);
    assert!(
        !scratch.storage().exists(),
        "the storage directory is not created"
    );
    Ok(())
}

/// A `..` escape under a storage directory that does not exist resolves through the missing
/// prefix as Python's non-strict `resolve()` does, lands outside, and is skipped.
#[test]
fn a_dotdot_escape_under_a_missing_storage_directory_is_skipped() -> Result<()> {
    let scratch = Scratch::new("absent-escape")?;
    std::fs::remove_dir(scratch.storage())?;
    let outside = scratch.write("outside/secret.txt")?;
    let removed = retention::delete_paths(
        &scratch.storage(),
        &[scratch.arg("storage/../outside/secret.txt")],
    );
    assert_eq!(removed, 0);
    assert!(outside.exists(), "the file outside survives");
    Ok(())
}

/// A symlinked directory inside storage that points outside is followed, so a file reached
/// through it is skipped, including after a missing component and a `..`, where every
/// later component is still resolved.
#[cfg(unix)]
#[test]
fn a_symlinked_directory_that_leaves_storage_is_skipped() -> Result<()> {
    let scratch = Scratch::new("dirlink")?;
    let outside = scratch.write("outside/secret.txt")?;
    std::os::unix::fs::symlink(scratch.0.join("outside"), scratch.storage().join("dirlink"))?;
    let removed = retention::delete_paths(
        &scratch.storage(),
        &[
            scratch.arg("storage/dirlink/secret.txt"),
            scratch.arg("storage/missing/../dirlink/secret.txt"),
        ],
    );
    assert_eq!(removed, 0);
    assert!(outside.exists(), "the file outside survives");
    Ok(())
}

/// A dangling symlink inside storage whose target lies outside resolves to that target, as
/// Python's does, and is skipped; the link itself stays.
#[cfg(unix)]
#[test]
fn a_dangling_link_that_points_outside_is_skipped() -> Result<()> {
    let scratch = Scratch::new("dangling")?;
    let link = scratch.storage().join("dangling.txt");
    std::os::unix::fs::symlink(scratch.0.join("outside/absent.txt"), &link)?;
    let removed =
        retention::delete_paths(&scratch.storage(), &[link.to_string_lossy().into_owned()]);
    assert_eq!(removed, 0);
    assert!(link.symlink_metadata().is_ok(), "the link itself survives");
    Ok(())
}

/// A sibling whose name extends the storage directory's is outside it: containment is by
/// path components, never by string prefix.
#[test]
fn a_sibling_sharing_the_storage_prefix_is_skipped() -> Result<()> {
    let scratch = Scratch::new("sibling")?;
    let sibling = scratch.write("storage-evil/x.txt")?;
    let removed = retention::delete_paths(&scratch.storage(), &[scratch.arg("storage-evil/x.txt")]);
    assert_eq!(removed, 0);
    assert!(sibling.exists(), "the sibling's file survives");
    Ok(())
}

/// Only files are unlinked: a directory inside storage fails its unlink, as Python's
/// `Path.unlink` does, is not counted and stays with its contents.
#[test]
fn a_directory_inside_storage_is_not_removed() -> Result<()> {
    let scratch = Scratch::new("directory")?;
    let kept = scratch.write("storage/sub/kept.txt")?;
    let removed = retention::delete_paths(&scratch.storage(), &[scratch.arg("storage/sub")]);
    assert_eq!(removed, 0);
    assert!(kept.exists(), "the directory and its file stay");
    Ok(())
}
