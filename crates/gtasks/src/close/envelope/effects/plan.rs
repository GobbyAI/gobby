//! Archives a terminal epic's registered plan and compensates a failed database write.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::path::{Component, Path, PathBuf};

use gobby_core::postgres_pool::Pool;
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, RenameFlags};
use rustix::io::Errno;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::lock_committed_close;

type ArchiveError = Box<dyn std::error::Error + Send + Sync>;

pub(in crate::close::envelope) async fn archive_terminal_plan(
    pool: &Pool,
    task: &str,
    stamp: &str,
    machine: &str,
) {
    let mut moved = None;
    let mut coverage = None;
    let result: Result<(), ArchiveError> = pool
        .fenced_transaction(None, async |tx| {
            if !lock_committed_close(tx, task, stamp).await? {
                return Ok(());
            }
            let Some(row) = tx.query_opt(
                "SELECT plan.id, plan.plan_path, plan.state, checkout.root_path,
                        plan.project_id::text, plan.root_task_ref, plan.plan_id, plan.plan_kind
                 FROM tasks t
                 JOIN plans plan ON plan.project_id = t.project_id
                 JOIN project_checkouts checkout ON checkout.project_id = t.project_id
                  AND checkout.machine_id = $2::text::uuid
                 WHERE t.id = $1::text::uuid AND t.closed_at IS NOT NULL AND t.task_type = 'epic'
                  AND (plan.plan_id = COALESCE('#' || NULLIF(t.seq_num, 0)::text, t.id::text)
                    OR ltrim(plan.root_task_ref, '#') = COALESCE(NULLIF(t.seq_num, 0)::text, t.id::text))
                 ORDER BY plan.updated_at DESC, plan.id LIMIT 1 FOR UPDATE OF plan",
                &[&task, &machine],
            ).await? else {
                return Ok(());
            };
            if row.try_get::<_, String>(2)? == "archived" {
                return Ok(());
            }
            let id: Uuid = row.try_get(0)?;
            let stored_path: String = row.try_get(1)?;
            let root: String = row.try_get(3)?;
            if row.try_get::<_, String>(7)? != "strategy" {
                let project: String = row.try_get(4)?;
                let task_ref: String = row.try_get(5)?;
                let plan: String = row.try_get(6)?;
                coverage = coverage_path(&project, &task_ref, &plan).map(|path| (root.clone(), path));
            }
            let (relative, movement) = tokio::task::spawn_blocking(move || {
                move_plan(Path::new(&root), Path::new(&stored_path))
            }).await??;
            moved = Some(movement);
            tx.execute(
                "UPDATE plans SET state = 'archived', plan_path = $2, archived_at = now(), updated_at = now()
                 WHERE id = $1",
                &[&id, &relative],
            ).await?;
            Ok(())
        })
        .await;
    match result {
        Ok(()) => {
            if let Some(movement) = moved.as_mut() {
                movement.committed = true;
            }
            if let Some((root, path)) = coverage {
                let result: Result<(), ArchiveError> = pool
                    .fenced_transaction(None, async |tx| {
                        if lock_committed_close(tx, task, stamp).await? {
                            tokio::task::spawn_blocking(move || {
                                remove_coverage(Path::new(&root), &path)
                            })
                            .await??;
                        }
                        Ok(())
                    })
                    .await;
                if let Err(error) = result {
                    tracing::warn!(target: "gobby.tasks", %task, %error, "could not remove archived plan coverage");
                }
            }
        }
        Err(error) => {
            tracing::warn!(target: "gobby.tasks", %task, %error, "could not archive terminal plan");
        }
    }
}

fn move_plan(root: &Path, stored: &Path) -> io::Result<(String, PlanMove)> {
    let relative = if stored.is_absolute() {
        stored
            .strip_prefix(root)
            .map_err(|_| io::Error::other("plan must be inside project checkout"))?
    } else {
        stored
    };
    if relative.as_os_str().is_empty()
        || !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(io::Error::other("invalid relative plan path"));
    }
    let suffix = relative.strip_prefix(".gobby/plans").unwrap_or(relative);
    if suffix.as_os_str().is_empty() {
        return Err(io::Error::other("invalid plan filename"));
    }
    let archived = Path::new(".gobby/plans/completed").join(suffix);
    let root = File::open(root)?;
    let (source, source_name) = open_parent(&root, relative, false)?;
    let stat = fs::statat(&source, source_name, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(io::Error::other(
            "plan must be a regular file inside project checkout",
        ));
    }
    let (destination, destination_name) = open_parent(&root, &archived, true)?;
    move_file(&source, source_name, &destination, destination_name)?;
    Ok((
        archived.to_string_lossy().into_owned(),
        PlanMove {
            source,
            source_name: source_name.to_owned(),
            destination,
            destination_name: destination_name.to_owned(),
            committed: false,
        },
    ))
}

fn open_parent<'a>(root: &File, relative: &'a Path, create: bool) -> io::Result<(File, &'a OsStr)> {
    let name = relative
        .file_name()
        .ok_or_else(|| io::Error::other("missing filename"))?;
    let mut directory = root.try_clone()?;
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    for part in relative.parent().into_iter().flat_map(Path::components) {
        let Component::Normal(part) = part else {
            return Err(io::Error::other("invalid parent path"));
        };
        if create {
            match fs::mkdirat(&directory, part, Mode::from_raw_mode(0o777)) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(error) => return Err(error.into()),
            }
        }
        directory = fs::openat(&directory, part, flags, Mode::empty())?.into();
    }
    Ok((directory, name))
}

fn move_file(source: &File, name: &OsStr, destination: &File, target: &OsStr) -> io::Result<()> {
    match fs::renameat_with(source, name, destination, target, RenameFlags::NOREPLACE) {
        Ok(()) => return Ok(()),
        Err(Errno::XDEV) => {}
        Err(error) => return Err(error.into()),
    }
    let mut input: File = fs::openat(
        source,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )?
    .into();
    let stat = fs::fstat(&input)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(io::Error::other("plan must be a regular file"));
    }
    let mut output: File = fs::openat(
        destination,
        target,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
        Mode::from_raw_mode(stat.st_mode & 0o777),
    )?
    .into();
    let copied = io::copy(&mut input, &mut output)
        .and_then(|_| output.sync_all())
        .and_then(|()| fs::unlinkat(source, name, AtFlags::empty()).map_err(io::Error::from));
    if copied.is_err()
        && let Err(error) = fs::unlinkat(destination, target, AtFlags::empty())
    {
        tracing::warn!(target: "gobby.tasks", %error, "could not remove incomplete plan archive");
    }
    copied
}

fn coverage_path(project: &str, task_ref: &str, plan: &str) -> Option<PathBuf> {
    let project = coverage_component(project)?;
    let task = coverage_component(task_ref.strip_prefix('#').unwrap_or(task_ref))?;
    let plan = coverage_component(plan)?;
    Some(
        Path::new(".gobby/plans/coverage")
            .join(project)
            .join(task)
            .join(format!("{plan}.coverage.yaml")),
    )
}

fn coverage_component(raw: &str) -> Option<String> {
    let replaced: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = replaced.trim_matches(['-', '.', '_']);
    if trimmed.is_empty() {
        return None;
    }
    let mut value = if trimmed.len() > 64 {
        let hash = Sha256::digest(raw.as_bytes());
        let prefix = u32::from_be_bytes([hash[0], hash[1], hash[2], hash[3]]) >> 4;
        format!("{}-{prefix:07x}", &trimmed[..56])
    } else {
        trimmed.to_owned()
    };
    let upper = value.to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || upper
            .strip_prefix("COM")
            .or_else(|| upper.strip_prefix("LPT"))
            .is_some_and(|suffix| matches!(suffix.as_bytes(), [b'1'..=b'9']))
    {
        value.push('_');
    }
    Some(value)
}

fn remove_coverage(root: &Path, relative: &Path) -> io::Result<()> {
    let removed = (|| {
        let (parent, name) = open_parent(&File::open(root)?, relative, false)?;
        fs::unlinkat(&parent, name, AtFlags::empty())?;
        Ok::<_, io::Error>(())
    })();
    match removed {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

struct PlanMove {
    source: File,
    source_name: OsString,
    destination: File,
    destination_name: OsString,
    committed: bool,
}

impl Drop for PlanMove {
    fn drop(&mut self) {
        if !self.committed
            && let Err(error) = move_file(
                &self.destination,
                &self.destination_name,
                &self.source,
                &self.source_name,
            )
        {
            tracing::warn!(target: "gobby.tasks", %error, "could not restore plan after archive write failed");
        }
    }
}
