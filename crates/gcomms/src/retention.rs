//! Communications message retention: the two COMMS-1 steps of the `comms-message-cleanup`
//! row (`src/gobby/worker/periodic/messaging.py`, `_Comms.comms_messages` and
//! `_Comms.comms_message_attachment_files`).

use std::ffi::OsString;
use std::io;
use std::path::{Component, Path, PathBuf};

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use crate::store::StoreError;

mod orphans;

pub use orphans::sweep_orphan_files;

/// Current attachment locators across all machines sharing the communications hub.
pub async fn referenced_attachment_paths(pool: &Pool) -> Result<Vec<String>, StoreError> {
    pool.transaction(None, async |tx| {
        tx.query(
            "SELECT local_path FROM comms_attachments WHERE local_path IS NOT NULL",
            &[],
        )
        .await?
        .into_iter()
        .map(|row| Ok(row.try_get(0)?))
        .collect()
    })
    .await
}

/// Python's `_COMMS_CLEANUP_BATCH_LIMIT` (`src/gobby/runner_maintenance/messaging.py:15`).
pub const BATCH_LIMIT: i64 = 500;

/// Python's `COMMS_RETENTION_DAYS` (`src/gobby/worker/periodic/messaging.py:48`).
pub const RETENTION_DAYS: i64 = 30;

/// Symlinks followed while resolving one path before it is skipped as a loop.
const MAX_LINK_HOPS: usize = 40;

/// `LocalCommunicationsStore.delete_messages_before`'s statement, verbatim: the oldest
/// `limit` messages before the cutoff that carry no other machine's attachment, and the
/// local paths of this machine's attachments on them. The attachments go with their
/// messages through `comms_attachments_message_id_fkey`'s cascade.
const DELETE_MESSAGES_BEFORE: &str = "
WITH messages_to_delete AS MATERIALIZED (
    SELECT id FROM comms_messages
    WHERE created_at < $1
      AND NOT EXISTS (
          SELECT 1
          FROM comms_attachments
          WHERE comms_attachments.message_id = comms_messages.id
            AND comms_attachments.machine_id <> $2
      )
    ORDER BY created_at ASC
    LIMIT $3
), attachment_paths AS MATERIALIZED (
    SELECT local_path
    FROM comms_attachments
    WHERE message_id IN (SELECT id FROM messages_to_delete)
      AND machine_id = $2
      AND local_path IS NOT NULL
), deleted_messages AS (
    DELETE FROM comms_messages
    WHERE id IN (SELECT id FROM messages_to_delete)
    RETURNING id
)
SELECT
    (SELECT COUNT(*) FROM deleted_messages) AS deleted_count,
    COALESCE(
        (SELECT ARRAY_AGG(local_path) FROM attachment_paths),
        ARRAY[]::TEXT[]
    ) AS local_paths
";

/// `LocalCommunicationsStore.delete_messages_before` (`src/gobby/storage/communications.py`):
/// the deleted count and the local paths of this machine's attachments on them. The paths are
/// returned only after an observed commit, so an uncertain one leaves their files in place.
pub async fn delete_messages_before(
    pool: &Pool,
    cutoff: DateTime<Utc>,
    limit: i64,
    machine_id: Uuid,
) -> Result<(u64, Vec<String>), StoreError> {
    pool.transaction(None, async |txn| {
        let row = txn
            .query_one(DELETE_MESSAGES_BEFORE, &[&cutoff, &machine_id, &limit])
            .await?;
        let deleted: i64 = row.try_get("deleted_count")?;
        let paths: Vec<String> = row.try_get("local_paths")?;
        Ok((u64::try_from(deleted).unwrap_or_default(), paths))
    })
    .await
}

/// `AttachmentManager.delete_paths` (`src/gobby/communications/attachments.py`): unlinks each
/// path that resolves strictly inside the resolved storage directory and counts it, a file
/// already gone included (`missing_ok=True`). The directory itself and every path that
/// resolves outside it are skipped, compared by path components. A path that cannot be
/// expanded or resolved is skipped, as Python skips one whose `resolve()` raises.
pub fn delete_paths(storage_dir: &Path, paths: &[String]) -> usize {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let Some(storage) = resolve(storage_dir) else {
        return 0;
    };
    let mut removed = 0;
    for local in paths {
        let Some(path) = expand_user(local, home.as_deref()).and_then(|path| resolve(&path)) else {
            continue;
        };
        if path == storage || !path.starts_with(&storage) {
            tracing::warn!(
                target: "gobby.communications",
                "Skipping attachment path outside storage directory: {}",
                path.display()
            );
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(error) if error.kind() == io::ErrorKind::NotFound => removed += 1,
            Err(error) => tracing::warn!(
                target: "gobby.communications",
                %error,
                "Failed to remove communication attachment {}",
                path.display()
            ),
        }
    }
    removed
}

/// `Path.expanduser`: a leading `~` component becomes `home`, Python's first source
/// (`$HOME`). Named differences, each failing closed so the path is skipped: with `$HOME`
/// unset Python falls back to the password database, with `$HOME` empty Python uses it as
/// is (`~/a` becomes `/a`), and `~user` Python expands through the password database;
/// here all three give `None`.
fn expand_user(path: &str, home: Option<&Path>) -> Option<PathBuf> {
    let Some(rest) = path.strip_prefix('~') else {
        return Some(PathBuf::from(path));
    };
    let home = home.filter(|home| !home.as_os_str().is_empty())?;
    if rest.is_empty() {
        return Some(home.to_path_buf());
    }
    rest.strip_prefix('/')
        .map(|tail| home.join(tail.trim_start_matches('/')))
}

/// One step still to apply while resolving.
enum Part {
    Root(OsString),
    Parent,
    Name(OsString),
}

fn parts(path: &Path) -> impl DoubleEndedIterator<Item = Part> + '_ {
    path.components().filter_map(|component| match component {
        Component::Prefix(_) | Component::RootDir => {
            Some(Part::Root(component.as_os_str().to_owned()))
        }
        Component::CurDir => None,
        Component::ParentDir => Some(Part::Parent),
        Component::Normal(name) => Some(Part::Name(name.to_owned())),
    })
}

/// `Path.resolve()` without `strict` (`os.path.realpath`): components apply left to right;
/// `..` takes the parent of what is resolved so far; a symlink is replaced by its target,
/// which resolves in turn, dangling or not; a component that cannot be read is kept as
/// written and resolution goes on with the next one. `None` when the path cannot be made
/// absolute or more than [`MAX_LINK_HOPS`] links are followed (named difference: Python
/// joins the rest of a looping path as written; here the path is skipped).
fn resolve(path: &Path) -> Option<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let mut pending: Vec<Part> = parts(&absolute).rev().collect();
    let mut resolved = PathBuf::new();
    let mut hops = 0;
    while let Some(part) = pending.pop() {
        match part {
            Part::Root(root) => resolved.push(root),
            Part::Parent => {
                resolved.pop();
            }
            Part::Name(name) => {
                let candidate = resolved.join(&name);
                let link = std::fs::symlink_metadata(&candidate)
                    .ok()
                    .filter(|metadata| metadata.file_type().is_symlink())
                    .and_then(|_| std::fs::read_link(&candidate).ok());
                match link {
                    Some(target) => {
                        hops += 1;
                        if hops > MAX_LINK_HOPS {
                            return None;
                        }
                        pending.extend(parts(&target).rev());
                    }
                    None => resolved = candidate,
                }
            }
        }
    }
    Some(resolved)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::expand_user;

    #[test]
    fn a_leading_tilde_becomes_home() {
        let home = Some(Path::new("/home/someone"));
        assert_eq!(expand_user("~", home), Some(PathBuf::from("/home/someone")));
        assert_eq!(
            expand_user("~/a/b.txt", home),
            Some(PathBuf::from("/home/someone/a/b.txt"))
        );
        assert_eq!(
            expand_user("/x/~/y", home),
            Some(PathBuf::from("/x/~/y")),
            "only a leading tilde expands"
        );
    }

    /// Named differences: Python falls back to the password database for an unset `$HOME`
    /// and for `~user`, and uses an empty `$HOME` as is; here the path is skipped.
    #[test]
    fn a_tilde_without_a_home_or_naming_a_user_is_skipped() {
        assert_eq!(expand_user("~/a", None), None);
        assert_eq!(expand_user("~/a", Some(Path::new(""))), None);
        assert_eq!(expand_user("~someone/a", Some(Path::new("/home/me"))), None);
    }
}
