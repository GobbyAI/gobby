//! A tool-chat principal reads only through the checkout directory it was started in.
//!
//! The launcher starts gcode inside the checkout descriptor it holds, so `.` is that checkout
//! whatever its name leads to later. [`admit`] holds `.` before any path is resolved and refuses
//! what cannot be anchored to it: a `--project` path, a command that does not read through the held
//! directory yet, and a working directory that is not the checkout root. [`bind`] then ties the
//! resolved context to the held directory. Every file a converted command reads is opened below the
//! held descriptor, refusing a link on the way and any file that is not regular.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use gobby_core::grant::{self, PrincipalKind};

use crate::cli::Cli;
use crate::cli_error::CliError;
use crate::config::Context;
use crate::config::context::ProjectIdentity;
#[cfg(unix)]
use crate::config::context::normalize_project_id;
#[cfg(unix)]
use crate::config::{ProjectIdentitySource, ProjectIndexScope};

/// The commands that read only through the held checkout. Every other command is refused for a
/// tool-chat principal until it does.
const CONVERTED: &[&str] = &[
    "symbol-at",
    "grep",
    "symbol",
    "symbols",
    "outline",
    "search",
    "search-symbol",
    "search-text",
    "search-content",
    "tree",
    "repo-outline",
    "kinds",
    "callers",
    "callees",
    "usages",
    "imports",
    "path",
    "blast-radius",
];

/// What a many-file read leaves out when a row cannot be reached through the held checkout.
const DROPPED_NOTE: &str = "not reachable through the held checkout";

/// The checkout a tool-chat process holds.
pub(crate) struct Anchor {
    #[cfg(unix)]
    held: std::os::fd::OwnedFd,
    #[cfg(not(unix))]
    never: std::convert::Infallible,
}

static ANCHOR: OnceLock<Anchor> = OnceLock::new();
/// The indexed paths this process's reads left out. A file several reads offer is dropped once.
static DROPPED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// The held checkout when this process serves a tool-chat principal.
pub(crate) fn current() -> Option<&'static Anchor> {
    ANCHOR.get()
}

/// Holds the working directory for a tool-chat principal and refuses what it cannot anchor. Any
/// other principal is left to the ordinary resolution.
pub(crate) fn admit(cli: &Cli) -> anyhow::Result<()> {
    if !serves_tool_chat() {
        return Ok(());
    }
    if cli.project.is_some() {
        return Err(unanchored("a tool-chat read takes no --project path"));
    }
    let matches = <Cli as clap::CommandFactory>::command().try_get_matches()?;
    let Some((command, arguments)) = matches.subcommand() else {
        return Err(unanchored("a tool-chat read names a command"));
    };
    let words: Vec<&str> = [Some(command), arguments.subcommand_name()]
        .into_iter()
        .flatten()
        .collect();
    if !PrincipalKind::admits_tool_chat_gcode(&words) || !CONVERTED.contains(&command) {
        return Err(unanchored(&format!(
            "`{}` does not read through the held checkout",
            words.join(" ")
        )));
    }
    let anchor = Anchor::hold()?;
    // The process admits once; a second set cannot happen and would keep the first anchor.
    let _ = ANCHOR.set(anchor);
    Ok(())
}

/// Ties the resolved context to the held checkout. A verified tool-chat principal that was not
/// admitted through [`admit`] is refused, so an unreadable bootstrap cannot skip the anchor.
pub(crate) fn bind(ctx: &Context) -> anyhow::Result<()> {
    let tool_chat = ctx
        .grant_ai
        .as_ref()
        .is_some_and(|runtime| runtime.bundle.principal.kind == PrincipalKind::ToolChat);
    match current() {
        None if tool_chat => Err(unanchored(
            "a tool-chat read runs only through a held checkout",
        )),
        None => Ok(()),
        Some(anchor) if anchor.is(&ctx.project_root) => Ok(()),
        Some(_) => Err(unanchored(
            "the resolved checkout is not the held directory",
        )),
    }
}

/// The refusal for a read that cannot be anchored to the held checkout.
pub(crate) fn unanchored(reason: &str) -> anyhow::Error {
    CliError::managed_read_unanchored(reason).into()
}

/// The checkout-relative spelling of `requested`. Only plain names and `.` are accepted, so the
/// spelling cannot leave the held checkout; nothing on disk is consulted.
pub(crate) fn spelled(requested: &str) -> anyhow::Result<String> {
    let mut names = Vec::new();
    for component in Path::new(requested).components() {
        match component {
            Component::Normal(name) => names.push(
                name.to_str()
                    .ok_or_else(|| unanchored("a tool-chat path is not UTF-8"))?,
            ),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(unanchored(&format!(
                    "`{requested}` is not a path below the held checkout"
                )));
            }
        }
    }
    Ok(names.join("/"))
}

/// Keeps the indexed paths the held checkout still reaches as regular files and counts the rest.
pub(crate) fn reachable(anchor: &Anchor, paths: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut kept = Vec::new();
    for path in paths {
        if anchor.reaches(&path) {
            kept.push(path);
        } else {
            dropped().insert(path);
        }
    }
    kept
}

/// Refuses a single-file read whose file the held checkout does not reach as a regular file.
pub(crate) fn require(anchor: &Anchor, relative: &str) -> anyhow::Result<()> {
    if anchor.reaches(relative) {
        Ok(())
    } else {
        Err(unanchored(&format!(
            "`{relative}` is not a regular file below the held checkout"
        )))
    }
}

/// The dropped paths. A panic while they were held left the set whole, so a poisoned lock is
/// recovered rather than refused.
fn dropped() -> MutexGuard<'static, BTreeSet<String>> {
    DROPPED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Names the rows a many-file read left out, and that the index was served without a refresh.
pub(crate) fn print_notes(quiet: bool) {
    if current().is_none() {
        return;
    }
    let dropped = dropped().len();
    if dropped > 0 {
        eprintln!(
            "note: {dropped} file(s) dropped: {DROPPED_NOTE} ({})",
            CliError::MANAGED_READ_UNANCHORED
        );
    }
    if !quiet {
        eprintln!("note: index freshness not checked for a tool-chat read");
    }
}

/// Whether the managed bootstrap names a tool-chat principal. An unreadable bootstrap is left to
/// grant acquisition, which reports it, and [`bind`] refuses a verified tool-chat principal then.
fn serves_tool_chat() -> bool {
    std::env::var_os(grant::MANAGED_BOOTSTRAP_ENV)
        .and_then(|path| grant::load_grant_file(Path::new(&path)).ok())
        .is_some_and(|bundle| bundle.principal.kind == PrincipalKind::ToolChat)
}

#[cfg(unix)]
impl Anchor {
    /// Holds `.` and confirms it is a checkout root by reading its identity file through it.
    fn hold() -> anyhow::Result<Self> {
        Self::hold_at(Path::new("."))
    }

    fn hold_at(directory: &Path) -> anyhow::Result<Self> {
        let held = std::os::fd::OwnedFd::from(
            std::fs::File::open(directory)
                .map_err(|_| unanchored("the working directory cannot be held"))?,
        );
        let anchor = Self { held };
        if anchor.read(".gobby/project.json").is_err() {
            return Err(unanchored("the working directory is not the checkout root"));
        }
        Ok(anchor)
    }

    /// The identity of the held checkout and the project id its `.gobby/project.json` names. The
    /// working directory's name is used only after it is shown to be the held directory, and only
    /// as a name: every identity file is read through the held descriptor.
    pub(crate) fn identity(&self) -> anyhow::Result<(ProjectIdentity, String)> {
        let root = std::env::current_dir()
            .and_then(|cwd| cwd.canonicalize())
            .map_err(|_| unanchored("the held checkout has no name"))?;
        if !self.is(&root) {
            return Err(unanchored(
                "the resolved checkout is not the held directory",
            ));
        }
        self.held_identity(root)
    }

    /// The identity [`identity`](Self::identity) derives once `root` is known to name the held
    /// directory. The checks follow `resolve_project_identity`: an isolation marker first, then a
    /// linked worktree, then the project file.
    fn held_identity(&self, root: PathBuf) -> anyhow::Result<(ProjectIdentity, String)> {
        use gobby_core::project::{
            code_index_id_for_canonical_root, parse_isolation_marker, parse_project_id,
            resolve_parent_project_root,
        };

        let checkout_id = text(self.read(".gobby/project.json")?)
            .and_then(|contents| parse_project_id(&contents).ok())
            .ok_or_else(|| unanchored("the held checkout's project file names no project id"))?;
        let marker = self
            .read_optional(".gobby/isolation.json")?
            .and_then(text)
            .and_then(|contents| parse_isolation_marker(&contents));
        let single = |project_id, source| ProjectIdentity {
            project_id,
            root: root.clone(),
            source,
            warning: None,
            index_scope: ProjectIndexScope::Single,
        };
        if let Some(marker) = marker {
            let (Some(parent_path), Some(parent_id)) = (
                marker.parent_project_path.as_deref(),
                marker.parent_project_id.as_deref(),
            ) else {
                return Err(unanchored(
                    "the held checkout's isolation marker names half a parent",
                ));
            };
            let parent_root = resolve_parent_project_root(&root, parent_path);
            if parent_root != root {
                let overlay_project_id = code_index_id_for_canonical_root(&root);
                let identity = ProjectIdentity {
                    project_id: overlay_project_id.clone(),
                    root: root.clone(),
                    source: ProjectIdentitySource::IsolatedOverlay,
                    warning: None,
                    index_scope: ProjectIndexScope::Overlay {
                        overlay_project_id,
                        overlay_root: root.clone(),
                        parent_project_id: normalize_project_id(parent_id)?,
                        parent_root,
                    },
                };
                return Ok((identity, checkout_id));
            }
        }
        let identity = if self.is_linked_worktree()? {
            single(
                code_index_id_for_canonical_root(&root),
                ProjectIdentitySource::LinkedWorktree,
            )
        } else {
            single(checkout_id.clone(), ProjectIdentitySource::ProjectJson)
        };
        Ok((identity, checkout_id))
    }

    /// Whether the held checkout is a linked Git worktree: its `.git` is a file naming a directory
    /// under the common directory's `worktrees`. A submodule's `.git` file names `modules` instead,
    /// and a main checkout or clone has a `.git` directory. A link is refused, never followed.
    fn is_linked_worktree(&self) -> anyhow::Result<bool> {
        use gobby_core::checkout_paths::{PathError, Target};

        match Target::below(&self.held, Path::new(".git")).and_then(Target::directory) {
            Ok(_) | Err(PathError::Denied) => return Ok(false),
            // Absent, or not a directory: a `.git` file is read below.
            Err(PathError::Missing) => {}
            Err(_) => return Err(refused(".git")),
        }
        let Some(contents) = self.read_optional(".git")?.and_then(text) else {
            return Ok(false);
        };
        let git_dir = contents
            .lines()
            .find_map(|line| line.strip_prefix("gitdir:"))
            .map(|value| Path::new(value.trim()).to_path_buf());
        Ok(git_dir.is_some_and(|git_dir| {
            git_dir
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|name| name == "worktrees")
        }))
    }

    /// The bytes of the regular file `relative` names below the held checkout. A link on the way,
    /// a special file or a missing file is refused without waiting on it.
    pub(crate) fn read(&self, relative: &str) -> anyhow::Result<Vec<u8>> {
        self.read_optional(relative)?
            .ok_or_else(|| refused(relative))
    }

    /// Like [`read`](Self::read), with a missing file as `None`. A link or special file is still
    /// refused.
    fn read_optional(&self, relative: &str) -> anyhow::Result<Option<Vec<u8>>> {
        use std::io::Read as _;

        use gobby_core::checkout_paths::{PathError, Target};

        let mut file =
            match Target::below(&self.held, Path::new(relative)).and_then(Target::open_file) {
                Ok(file) => file,
                Err(PathError::Missing) => return Ok(None),
                Err(_) => return Err(refused(relative)),
            };
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|_| refused(relative))?;
        Ok(Some(bytes))
    }

    fn reaches(&self, relative: &str) -> bool {
        use gobby_core::checkout_paths::Target;

        Target::below(&self.held, Path::new(relative))
            .and_then(Target::file)
            .is_ok()
    }

    fn is(&self, root: &Path) -> bool {
        use std::os::unix::fs::MetadataExt as _;

        let held = self
            .held
            .try_clone()
            .map(std::fs::File::from)
            .and_then(|held| held.metadata());
        let (Ok(held), Ok(root)) = (held, std::fs::metadata(root)) else {
            return false;
        };
        held.dev() == root.dev() && held.ino() == root.ino()
    }
}

#[cfg(unix)]
fn refused(relative: &str) -> anyhow::Error {
    unanchored(&format!(
        "`{relative}` is not a regular file below the held checkout"
    ))
}

#[cfg(unix)]
fn text(bytes: Vec<u8>) -> Option<String> {
    String::from_utf8(bytes).ok()
}

#[cfg(not(unix))]
impl Anchor {
    fn hold() -> anyhow::Result<Self> {
        Err(unanchored(
            "a held checkout descriptor is not available on this platform",
        ))
    }

    pub(crate) fn identity(&self) -> anyhow::Result<(ProjectIdentity, String)> {
        match self.never {}
    }

    pub(crate) fn read(&self, _relative: &str) -> anyhow::Result<Vec<u8>> {
        match self.never {}
    }

    fn reaches(&self, _relative: &str) -> bool {
        match self.never {}
    }

    fn is(&self, _root: &Path) -> bool {
        match self.never {}
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;

    use super::*;

    const HELD_ID: &str = "11111111-1111-4111-8111-111111111111";
    const PARENT_ID: &str = "22222222-2222-4222-8222-222222222222";
    const SWAPPED_ID: &str = "33333333-3333-4333-8333-333333333333";

    fn checkout(root: &Path, id: &str) {
        fs::create_dir_all(root.join(".gobby")).expect("create .gobby");
        fs::write(
            root.join(".gobby/project.json"),
            format!(r#"{{"id": "{id}"}}"#),
        )
        .expect("write project.json");
    }

    /// Holds `a`, then moves it away and puts a different checkout under its name.
    fn held_then_swapped(tmp: &Path) -> (Anchor, PathBuf) {
        let name = tmp.join("a");
        checkout(&name, HELD_ID);
        fs::write(
            name.join(".gobby/isolation.json"),
            format!(
                r#"{{"parent_project_path": "{}", "parent_project_id": "{PARENT_ID}"}}"#,
                tmp.join("parent").display()
            ),
        )
        .expect("write isolation.json");
        let anchor = Anchor::hold_at(&name).expect("hold");
        let name = name.canonicalize().expect("canonical name");
        fs::rename(&name, tmp.join("moved")).expect("move held checkout");
        checkout(&name, SWAPPED_ID);
        (anchor, name)
    }

    #[test]
    fn identity_files_are_read_through_the_held_checkout() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (anchor, name) = held_then_swapped(tmp.path());

        let (identity, checkout_id) = anchor.held_identity(name.clone()).expect("identity");

        assert_eq!(checkout_id, HELD_ID);
        assert_eq!(identity.source, ProjectIdentitySource::IsolatedOverlay);
        let ProjectIndexScope::Overlay {
            parent_project_id, ..
        } = identity.index_scope
        else {
            panic!("expected the held checkout's overlay scope");
        };
        assert_eq!(parent_project_id, PARENT_ID);
    }

    #[test]
    fn a_file_two_reads_offer_is_dropped_once() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (anchor, _) = held_then_swapped(tmp.path());
        let path = "src/dropped-once-by-two-reads.rs".to_string();

        assert!(reachable(&anchor, [path.clone()]).is_empty());
        assert!(reachable(&anchor, [path.clone()]).is_empty());

        let held = dropped();
        assert_eq!(held.iter().filter(|dropped| **dropped == path).count(), 1);
    }

    #[test]
    fn a_name_that_no_longer_leads_to_the_held_checkout_is_refused() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (anchor, name) = held_then_swapped(tmp.path());

        assert!(!anchor.is(&name));
        assert!(anchor.is(&tmp.path().join("moved")));
    }

    #[test]
    fn a_git_directory_file_or_link_is_told_apart_through_the_held_checkout() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().canonicalize().expect("canonical root");
        checkout(&root, HELD_ID);
        let anchor = Anchor::hold_at(&root).expect("hold");

        fs::create_dir(root.join(".git")).expect("create .git directory");
        let (identity, _) = anchor
            .held_identity(root.clone())
            .expect("main checkout identity");
        assert_eq!(identity.source, ProjectIdentitySource::ProjectJson);
        assert_eq!(identity.project_id, HELD_ID);
        fs::remove_dir(root.join(".git")).expect("remove .git directory");

        std::os::unix::fs::symlink(tmp.path(), root.join(".git")).expect("link .git");
        assert!(anchor.held_identity(root.clone()).is_err());
        fs::remove_file(root.join(".git")).expect("remove .git link");

        fs::write(root.join(".git"), "gitdir: /repo/.git/modules/sub\n").expect("write .git");
        let (identity, _) = anchor
            .held_identity(root.clone())
            .expect("submodule identity");
        assert_eq!(identity.source, ProjectIdentitySource::ProjectJson);
        assert_eq!(identity.project_id, HELD_ID);

        fs::write(root.join(".git"), "gitdir: /repo/.git/worktrees/wt\n").expect("write .git");
        let (identity, _) = anchor
            .held_identity(root.clone())
            .expect("worktree identity");
        assert_eq!(identity.source, ProjectIdentitySource::LinkedWorktree);
        assert_eq!(
            identity.project_id,
            gobby_core::project::code_index_id_for_canonical_root(&root)
        );
    }
}
