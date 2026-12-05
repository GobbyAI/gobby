//! The Unix export walk: the admission an [`ExportRoot`](crate::workflow_export::ExportRoot)
//! applies from `/` down to its kind directory.
//!
//! Every component is opened by `openat` with `O_DIRECTORY | O_NOFOLLOW` below its parent's
//! descriptor, lexically, with no canonicalization. A component writable by other is refused
//! unless it is an ancestor above the anchor owned by uid 0 and sticky. A component writable by
//! its group is accepted only when that group is the effective user's private group: the
//! user's primary gid, named as the user, listing no other member. `check_ancestor` and the
//! private root of `FilesHome::hold` keep their stricter rule.
#![cfg_attr(not(test), allow(dead_code))]

use super::unix::Held;
use super::{FilesHomeError, Hooks, RelName};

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

/// Whether `entry` is the private group of `user`, whose primary gid is `primary_gid`.
pub(crate) fn private_group(
    user: &[u8],
    primary_gid: libc::gid_t,
    entry: Option<&GroupEntry>,
) -> bool {
    let _ = (user, primary_gid, entry);
    false
}

/// The export walk: `anchor` (created with its missing ancestors when `create_anchor`), then
/// each `suffix` component, created when missing.
pub(super) fn hold_export(
    anchor: &std::path::Path,
    create_anchor: bool,
    suffix: &[&str],
    hooks: &Hooks,
) -> Result<(Held, Vec<RelName>), FilesHomeError> {
    let _ = (anchor, create_anchor, suffix, hooks);
    Err(FilesHomeError::Unsupported)
}

#[cfg(test)]
thread_local! {
    static SCRIPT: std::cell::RefCell<Option<Lookup>> = const { std::cell::RefCell::new(None) };
}

/// Test builds never call the account databases: the lookup is this thread's script, and with
/// no script there is no private group.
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

#[cfg(test)]
#[path = "export_unix/tests.rs"]
mod tests;
