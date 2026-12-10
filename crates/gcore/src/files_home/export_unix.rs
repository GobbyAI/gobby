//! The Unix export walk: the admission an [`ExportRoot`](crate::workflow_export::ExportRoot)
//! applies from `/` down to its kind directory.
//!
//! Every component is opened by `openat` with `O_DIRECTORY | O_NOFOLLOW` below its parent's
//! descriptor, lexically, with no canonicalization. An ancestor above the anchor is owned by uid
//! 0 or the effective uid; the anchor and every suffix component by the effective uid. A
//! component writable by other is refused unless it is an ancestor above the anchor owned by uid
//! 0 and sticky. A component writable by its group is accepted only when that group is the
//! effective user's private group: the user's primary gid, named as the user, listing no other
//! member. `check_ancestor` and the private root of `FilesHome::hold` keep their stricter rule.
//!
//! Residual (recorded): an account whose own primary gid is the user's private group is a full
//! member that `gr_mem` does not list, so it passes the test. The walk holds descriptors and
//! publishes by descriptor-relative rename, so that account can change only what group write on
//! the folder already lets it change.
#![cfg_attr(not(test), allow(dead_code))]

use std::ffi::OsStr;
use std::io::ErrorKind;
use std::os::fd::{AsFd as _, AsRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use super::sys::{self, DIRECTORY_FLAGS};
use super::unix::{
    Anchor, CaptureSource, Held, capture_name, effective_uid, list_parked, open_capture,
    refuse_component,
};
use super::{FilesHomeError, Hooks, RelName, Untrusted};

/// A group database entry, as `getgrgid_r` reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GroupEntry {
    pub gid: libc::gid_t,
    pub name: Vec<u8>,
    pub members: Vec<Vec<u8>>,
}

/// What the private-group test reads: the effective user's name and primary gid
/// (`getpwuid_r`) and the directory group's entry (`getgrgid_r`, `None` when the lookup fails).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Lookup {
    pub user: Vec<u8>,
    pub primary_gid: libc::gid_t,
    pub entry: Option<GroupEntry>,
}

/// Whether `entry` is the private group of `user`, whose primary gid is `primary_gid`: the
/// entry's gid is that primary gid, its name is the user's, and it lists no other member.
pub(crate) fn private_group(
    user: &[u8],
    primary_gid: libc::gid_t,
    entry: Option<&GroupEntry>,
) -> bool {
    entry.is_some_and(|entry| {
        entry.gid == primary_gid
            && entry.name == user
            && entry.members.iter().all(|member| member == user)
    })
}

/// Where a component stands in the walk.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    /// Above the anchor, existing.
    Above,
    /// Above a global home's anchor, created by this walk.
    Created,
    /// The anchor.
    Anchor,
    /// Below the anchor.
    Suffix,
}

/// The export admission of one directory.
fn admit(status: &libc::stat, euid: libc::uid_t, place: Place) -> Result<(), FilesHomeError> {
    let foreign = match place {
        Place::Above => status.st_uid != 0 && status.st_uid != euid,
        Place::Created | Place::Anchor | Place::Suffix => status.st_uid != euid,
    };
    if foreign {
        return Err(FilesHomeError::Untrusted(match place {
            Place::Above => Untrusted::AncestorOwner,
            Place::Created | Place::Anchor | Place::Suffix => Untrusted::RootOwner,
        }));
    }
    let root_sticky =
        place == Place::Above && status.st_uid == 0 && status.st_mode & libc::S_ISVTX != 0;
    let other_write = status.st_mode & 0o002 != 0;
    let group_write = status.st_mode & 0o020 != 0;
    if !root_sticky && (other_write || (group_write && !private_gid(status.st_gid))) {
        return Err(FilesHomeError::Untrusted(Untrusted::AncestorWritable));
    }
    Ok(())
}

/// Whether `gid` is the effective user's private group. Only called for a mode with group write
/// and no other write; a failed lookup counts as no private group.
fn private_gid(gid: libc::gid_t) -> bool {
    lookup(gid).is_some_and(|found| {
        let entry = found.entry.as_ref().filter(|entry| entry.gid == gid);
        private_group(&found.user, found.primary_gid, entry)
    })
}

/// The export walk: `anchor` (created with its missing ancestors when `create_anchor`), then
/// each `suffix` component, created at mode 0755 (less the umask) when missing. Every component
/// is admitted before the next is opened, so nothing is created below a refused component.
pub(super) fn hold_export(
    anchor: &Path,
    create_anchor: bool,
    suffix: &[&str],
    hooks: &Hooks,
) -> Result<(Held, Vec<RelName>), FilesHomeError> {
    if !anchor.is_absolute() {
        return Err(FilesHomeError::InvalidPath);
    }
    let names: Vec<&OsStr> = anchor
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name),
            Component::ParentDir => Some(OsStr::new("..")),
            _ => None,
        })
        .collect();
    let euid = effective_uid();
    let mut walked = PathBuf::from("/");
    let mut directory = sys::open_at(libc::AT_FDCWD, c"/", DIRECTORY_FLAGS, 0)?;
    let root_place = if names.is_empty() {
        Place::Anchor
    } else {
        Place::Above
    };
    let mut anchors = vec![anchor_of(&directory, &walked, euid, root_place, hooks)?];
    let mut created_links = Vec::new();
    let mut parent = None;
    let last = names.len();
    for (index, name) in names.iter().enumerate() {
        let is_anchor = index + 1 == last;
        let (next, created) = open_component(&directory, name, create_anchor)?;
        if created {
            created_links.push(directory.try_clone()?);
        }
        parent = Some(std::mem::replace(&mut directory, next));
        walked.push(name);
        let place = if is_anchor {
            Place::Anchor
        } else if created {
            Place::Created
        } else {
            Place::Above
        };
        anchors.push(anchor_of(&directory, &walked, euid, place, hooks)?);
        if is_anchor {
            break;
        }
    }
    for name in suffix {
        let (next, created) = open_component(&directory, OsStr::new(name), true)?;
        if created {
            created_links.push(directory.try_clone()?);
        }
        parent = Some(std::mem::replace(&mut directory, next));
        walked.push(name);
        anchors.push(anchor_of(&directory, &walked, euid, Place::Suffix, hooks)?);
    }
    let root_anchor = anchors.pop().ok_or(FilesHomeError::InvalidPath)?;
    // An existing capture directory is opened now, for its parked names; a missing one is
    // created only by the first checked unlink.
    let (capture, capture_source, parked) = match (parent, walked.file_name()) {
        (Some(parent), Some(root)) => {
            let name = capture_name(root.as_bytes())?;
            let dev = root_anchor.identity.dev;
            match open_capture(&parent, &name, dev, euid, false, hooks) {
                Some(opened) => {
                    let parked = list_parked(&opened);
                    (OnceLock::from(Some(opened)), None, parked)
                }
                None => {
                    let source = CaptureSource { parent, name, dev };
                    (OnceLock::new(), Some(source), Vec::new())
                }
            }
        }
        _ => (OnceLock::new(), None, Vec::new()),
    };
    let held = Held {
        root: directory,
        root_anchor,
        ancestors: anchors,
        capture,
        capture_source,
        regular_leaf: true,
        created: Mutex::new(created_links),
    };
    Ok((held, parked))
}

/// Opens `name` below `directory` without following a symlink; a missing name is created at
/// mode 0755 when `create`, else refused as no directory. Also says whether it was created.
fn open_component(
    directory: &OwnedFd,
    name: &OsStr,
    create: bool,
) -> Result<(OwnedFd, bool), FilesHomeError> {
    let name = sys::c_name(name.as_bytes())?;
    let parent = directory.as_raw_fd();
    match sys::open_at(parent, &name, DIRECTORY_FLAGS, 0) {
        Ok(opened) => Ok((opened, false)),
        Err(error) if error.kind() == ErrorKind::NotFound && create => {
            let created = match sys::mkdir_at_mode(parent, &name, 0o755) {
                Ok(()) => true,
                Err(error) if error.kind() == ErrorKind::AlreadyExists => false,
                Err(error) => return Err(error.into()),
            };
            sys::open_at(parent, &name, DIRECTORY_FLAGS, 0)
                .map(|opened| (opened, created))
                .map_err(|error| refuse_component(parent, &name, error))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            Err(FilesHomeError::Untrusted(Untrusted::NotDirectory))
        }
        Err(error) => Err(match refuse_component(parent, &name, error) {
            FilesHomeError::Io(error) if error.raw_os_error() == Some(libc::ENOTDIR) => {
                FilesHomeError::Untrusted(Untrusted::NotDirectory)
            }
            refused => refused,
        }),
    }
}

/// Admits the opened `directory` at `place` and returns its anchor.
fn anchor_of(
    directory: &OwnedFd,
    walked: &Path,
    euid: libc::uid_t,
    place: Place,
    hooks: &Hooks,
) -> Result<Anchor, FilesHomeError> {
    let status = sys::fstat(directory.as_fd())?;
    #[cfg(test)]
    let status = {
        let point = match place {
            Place::Above | Place::Created => None,
            Place::Anchor => Some(super::hook::Point::ExportAnchor),
            Place::Suffix => Some(super::hook::Point::ExportComponent),
        };
        match point.map(|point| super::hook::fire(hooks, point)) {
            Some(super::hook::Action::Fail(error)) => return Err(error.into()),
            Some(super::hook::Action::ForeignOwner) => {
                let mut forged = status;
                forged.st_uid = euid.wrapping_add(1);
                forged
            }
            _ => status,
        }
    };
    #[cfg(not(test))]
    let _ = hooks;
    admit(&status, euid, place)?;
    Ok(Anchor {
        path: sys::c_name(walked.as_os_str().as_bytes())?,
        identity: sys::identity(&status),
    })
}

#[cfg(test)]
thread_local! {
    static SCRIPT: std::cell::RefCell<Option<Lookup>> = const { std::cell::RefCell::new(None) };
}

/// Test builds never call the account databases: the lookup is this thread's script, and with
/// no script there is no private group.
#[cfg(test)]
fn lookup(gid: libc::gid_t) -> Option<Lookup> {
    let _ = gid;
    SCRIPT.with(|script| script.borrow().clone())
}

#[cfg(not(test))]
fn lookup(gid: libc::gid_t) -> Option<Lookup> {
    let (user, primary_gid) = accounts::passwd_by_uid(effective_uid())?;
    Some(Lookup {
        user,
        primary_gid,
        entry: accounts::group_by_gid(gid),
    })
}

/// The home directory of the real uid's account (`None`) or of the named account, as Python's
/// `posixpath.expanduser` reads it; `None` when there is no such entry.
pub(crate) fn account_home(name: Option<&[u8]>) -> Option<Vec<u8>> {
    accounts::home(name)
}

/// Scripts this thread's lookup until the returned guard drops.
#[cfg(test)]
pub(crate) fn script_lookup(lookup: Lookup) -> ScriptReset {
    SCRIPT.with(|script| *script.borrow_mut() = Some(lookup));
    ScriptReset(())
}

/// Clears this thread's lookup script when dropped.
#[cfg(test)]
pub(crate) struct ScriptReset(());

#[cfg(test)]
impl Drop for ScriptReset {
    fn drop(&mut self) {
        SCRIPT.with(|script| *script.borrow_mut() = None);
    }
}

#[cfg_attr(test, allow(dead_code))]
#[path = "export_unix/accounts.rs"]
mod accounts;

#[cfg(test)]
#[path = "export_unix/tests.rs"]
mod tests;
