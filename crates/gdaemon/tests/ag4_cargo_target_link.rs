//! The Cargo target link of a registered checkout, as Python's
//! `agents/cargo_target.py` `link_checkout_cargo_target` makes it.

use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use anyhow::Result;
use gobby_daemon::checkout_cargo_link::{CheckoutRegistrationEffects, link_checkout_cargo_target};
use gobby_projects::projects::cwd_marker_checkout::RegistrationEffects;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use crate::hook_execution::Logs;

const PROJECT: &str = "3f0c6b1e-5d2a-4c8e-9a71-0b6d2e4f8c19";

struct Layout {
    _temp: TempDir,
    root: PathBuf,
    build: PathBuf,
    checkout: PathBuf,
}

impl Layout {
    /// A Cargo checkout named `work` whose `.git` is a directory.
    fn cargo() -> Result<Self> {
        let layout = Self::bare()?;
        fs::write(layout.checkout.join("Cargo.toml"), "[workspace]\n")?;
        fs::create_dir(layout.checkout.join(".git"))?;
        Ok(layout)
    }

    fn bare() -> Result<Self> {
        let temp = TempDir::new()?;
        let root = temp.path().canonicalize()?;
        let build = root.join("build");
        let checkout = root.join("work");
        fs::create_dir(&checkout)?;
        Ok(Self {
            _temp: temp,
            root,
            build,
            checkout,
        })
    }

    /// `<build>/cargo-target-v2/<project>/<checkout name>-<16 hex of its path digest>`.
    fn desired(&self, project: &str) -> PathBuf {
        let digest = Sha256::digest(self.checkout.as_os_str().as_bytes());
        let hex: String = digest[..8]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        self.build
            .join("cargo-target-v2")
            .join(project)
            .join(format!("work-{hex}"))
    }

    fn target(&self) -> PathBuf {
        self.checkout.join("target")
    }

    fn link(&self) -> bool {
        link_checkout_cargo_target(&self.build, &self.checkout, PROJECT)
    }
}

fn owner(folder: &Path) -> Result<String> {
    Ok(fs::read_to_string(folder.join(".gobby-checkout"))?)
}

fn exclude_lines(common: &Path) -> Vec<String> {
    fs::read_to_string(common.join("info/exclude"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn a_checkout_without_a_cargo_manifest_gets_no_link() -> Result<()> {
    let layout = Layout::bare()?;
    fs::create_dir(layout.checkout.join(".git"))?;

    assert!(!layout.link());
    assert!(fs::symlink_metadata(layout.target()).is_err());
    assert!(!layout.build.exists());
    assert!(exclude_lines(&layout.checkout.join(".git")).is_empty());
    Ok(())
}

#[test]
fn a_fresh_checkout_is_linked_claimed_and_excluded_once() -> Result<()> {
    let layout = Layout::cargo()?;
    let desired = layout.desired(PROJECT);

    assert!(layout.link());
    assert_eq!(fs::read_link(layout.target())?, desired);
    assert!(desired.is_dir());
    assert_eq!(owner(&desired)?, layout.checkout.display().to_string());
    assert_eq!(exclude_lines(&layout.checkout.join(".git")), ["/target"]);

    assert!(layout.link());
    assert_eq!(fs::read_link(layout.target())?, desired);
    assert_eq!(exclude_lines(&layout.checkout.join(".git")), ["/target"]);
    Ok(())
}

#[test]
fn the_exclude_line_is_appended_after_existing_lines() -> Result<()> {
    let layout = Layout::cargo()?;
    fs::create_dir(layout.checkout.join(".git/info"))?;
    fs::write(layout.checkout.join(".git/info/exclude"), "*.log")?;

    assert!(layout.link());
    assert_eq!(
        exclude_lines(&layout.checkout.join(".git")),
        ["*.log", "/target"]
    );
    Ok(())
}

#[test]
fn a_linked_worktree_excludes_in_the_common_repository() -> Result<()> {
    let layout = Layout::bare()?;
    fs::write(layout.checkout.join("Cargo.toml"), "[workspace]\n")?;
    let main = layout.root.join("main");
    let private = main.join(".git/worktrees/work");
    fs::create_dir_all(&private)?;
    fs::write(private.join("commondir"), "../..\n")?;
    fs::write(
        layout.checkout.join(".git"),
        "gitdir: ../main/.git/worktrees/work\n",
    )?;

    assert!(layout.link());
    assert_eq!(exclude_lines(&main.join(".git")), ["/target"]);
    assert!(exclude_lines(&private).is_empty());
    Ok(())
}

#[test]
fn a_checkout_outside_a_repository_is_linked_without_an_exclude() -> Result<()> {
    let layout = Layout::bare()?;
    fs::write(layout.checkout.join("Cargo.toml"), "[workspace]\n")?;

    assert!(layout.link());
    assert_eq!(fs::read_link(layout.target())?, layout.desired(PROJECT));
    assert!(fs::symlink_metadata(layout.checkout.join(".git")).is_err());
    Ok(())
}

#[test]
fn unsafe_project_characters_become_dashes() -> Result<()> {
    let layout = Layout::cargo()?;

    assert!(link_checkout_cargo_target(
        &layout.build,
        &layout.checkout,
        "/team project!/"
    ));
    assert_eq!(
        fs::read_link(layout.target())?,
        layout.desired("team-project")
    );
    Ok(())
}

#[test]
fn an_existing_link_to_the_desired_folder_is_claimed() -> Result<()> {
    let layout = Layout::cargo()?;
    let desired = layout.desired(PROJECT);
    fs::create_dir_all(&desired)?;
    symlink(&desired, layout.target())?;

    assert!(layout.link());
    assert_eq!(fs::read_link(layout.target())?, desired);
    assert_eq!(owner(&desired)?, layout.checkout.display().to_string());
    assert_eq!(exclude_lines(&layout.checkout.join(".git")), ["/target"]);
    Ok(())
}

#[test]
fn a_gobby_link_under_an_older_build_root_is_repointed() -> Result<()> {
    let layout = Layout::cargo()?;
    let older = layout.root.join("old-root/work-folder");
    fs::create_dir_all(&older)?;
    fs::write(
        older.join(".gobby-checkout"),
        layout.checkout.display().to_string(),
    )?;
    symlink(&older, layout.target())?;
    let desired = layout.desired(PROJECT);

    assert!(layout.link());
    assert_eq!(fs::read_link(layout.target())?, desired);
    assert_eq!(owner(&desired)?, layout.checkout.display().to_string());
    assert!(older.is_dir());
    Ok(())
}

/// Named difference (6), coordinator 2970fa5f: relative link text resolves
/// against the checkout, where Python resolves it against its own cwd.
#[test]
fn a_relative_gobby_link_is_resolved_against_the_checkout() -> Result<()> {
    let layout = Layout::cargo()?;
    let older = layout.root.join("old-root/work-folder");
    fs::create_dir_all(&older)?;
    fs::write(
        older.join(".gobby-checkout"),
        layout.checkout.display().to_string(),
    )?;
    symlink("../old-root/work-folder", layout.target())?;
    let desired = layout.desired(PROJECT);

    assert!(layout.link());
    assert_eq!(fs::read_link(layout.target())?, desired);
    assert_eq!(owner(&desired)?, layout.checkout.display().to_string());
    Ok(())
}

#[test]
fn a_foreign_link_is_left_alone() -> Result<()> {
    let layout = Layout::cargo()?;
    let foreign = layout.root.join("hand-made");
    fs::create_dir(&foreign)?;
    fs::write(foreign.join(".gobby-checkout"), "/somewhere/else")?;
    symlink(&foreign, layout.target())?;

    assert!(!layout.link());
    assert_eq!(fs::read_link(layout.target())?, foreign);
    assert!(!layout.desired(PROJECT).exists());
    assert!(exclude_lines(&layout.checkout.join(".git")).is_empty());
    Ok(())
}

#[test]
fn a_target_directory_is_left_alone() -> Result<()> {
    let layout = Layout::cargo()?;
    fs::create_dir(layout.target())?;

    assert!(!layout.link());
    assert!(fs::symlink_metadata(layout.target())?.is_dir());
    assert!(!layout.desired(PROJECT).exists());
    assert!(exclude_lines(&layout.checkout.join(".git")).is_empty());
    Ok(())
}

// Named differences (coordinator 840959f7): each is a skip where Python proceeds, and the
// caller still gets Python's answer.

#[test]
fn an_owner_file_naming_another_checkout_skips_the_link() -> Result<()> {
    let layout = Layout::cargo()?;
    let desired = layout.desired(PROJECT);
    fs::create_dir_all(&desired)?;
    fs::write(desired.join(".gobby-checkout"), "/another/checkout")?;

    assert!(!layout.link());
    assert!(fs::symlink_metadata(layout.target()).is_err());
    assert_eq!(owner(&desired)?, "/another/checkout");
    Ok(())
}

#[test]
fn a_linked_git_folder_gets_no_exclude_line() -> Result<()> {
    let layout = Layout::bare()?;
    fs::write(layout.checkout.join("Cargo.toml"), "[workspace]\n")?;
    let elsewhere = layout.root.join("elsewhere.git");
    fs::create_dir(&elsewhere)?;
    symlink(&elsewhere, layout.checkout.join(".git"))?;

    assert!(layout.link());
    assert_eq!(fs::read_link(layout.target())?, layout.desired(PROJECT));
    assert!(!elsewhere.join("info").exists());
    Ok(())
}

#[test]
fn a_linked_commondir_gets_no_exclude_line() -> Result<()> {
    let layout = Layout::bare()?;
    fs::write(layout.checkout.join("Cargo.toml"), "[workspace]\n")?;
    let main = layout.root.join("main");
    let private = main.join(".git/worktrees/work");
    fs::create_dir_all(&private)?;
    let pointer = layout.root.join("commondir-text");
    fs::write(&pointer, "../..\n")?;
    symlink(&pointer, private.join("commondir"))?;
    fs::write(
        layout.checkout.join(".git"),
        "gitdir: ../main/.git/worktrees/work\n",
    )?;

    assert!(layout.link());
    assert!(exclude_lines(&main.join(".git")).is_empty());
    assert!(exclude_lines(&private).is_empty());
    Ok(())
}

/// A linked worktree whose `commondir` holds `text`; it returns the main and private
/// repository folders.
fn worktree_with_commondir(layout: &Layout, text: &[u8]) -> Result<(PathBuf, PathBuf)> {
    fs::write(layout.checkout.join("Cargo.toml"), "[workspace]\n")?;
    let main = layout.root.join("main");
    let private = main.join(".git/worktrees/work");
    fs::create_dir_all(&private)?;
    fs::write(private.join("commondir"), text)?;
    fs::write(
        layout.checkout.join(".git"),
        "gitdir: ../main/.git/worktrees/work\n",
    )?;
    Ok((main, private))
}

#[test]
fn a_commondir_that_is_not_utf8_gets_no_exclude_line() -> Result<()> {
    let layout = Layout::bare()?;
    let (main, private) = worktree_with_commondir(&layout, b"\xff\xfe\n")?;

    assert!(layout.link());
    assert!(exclude_lines(&main.join(".git")).is_empty());
    assert!(exclude_lines(&private).is_empty());
    Ok(())
}

/// Named difference: Python reads a commondir of any size.
#[test]
fn a_commondir_over_one_mebibyte_gets_no_exclude_line() -> Result<()> {
    let layout = Layout::bare()?;
    let mut text = b"../..".to_vec();
    text.resize(1024 * 1024 + 1, b'\n');
    let (main, private) = worktree_with_commondir(&layout, &text)?;

    assert!(layout.link());
    assert!(exclude_lines(&main.join(".git")).is_empty());
    assert!(exclude_lines(&private).is_empty());
    Ok(())
}

#[test]
fn an_exclude_file_that_is_not_utf8_is_left_alone() -> Result<()> {
    let layout = Layout::cargo()?;
    fs::create_dir(layout.checkout.join(".git/info"))?;
    let exclude = layout.checkout.join(".git/info/exclude");
    fs::write(&exclude, b"\xff\xfe\n")?;

    assert!(layout.link());
    assert_eq!(fs::read(&exclude)?, b"\xff\xfe\n");
    Ok(())
}

#[test]
fn a_git_pointer_that_is_not_utf8_gets_no_exclude_line() -> Result<()> {
    let layout = Layout::bare()?;
    fs::write(layout.checkout.join("Cargo.toml"), "[workspace]\n")?;
    fs::write(layout.checkout.join(".git"), b"gitdir: \xff\xfe\n")?;

    assert!(layout.link());
    assert_eq!(fs::read_link(layout.target())?, layout.desired(PROJECT));
    Ok(())
}

#[test]
fn a_linked_exclude_file_is_left_alone() -> Result<()> {
    let layout = Layout::cargo()?;
    let outside = layout.root.join("outside-exclude");
    fs::write(&outside, "*.log\n")?;
    fs::create_dir(layout.checkout.join(".git/info"))?;
    symlink(&outside, layout.checkout.join(".git/info/exclude"))?;

    assert!(layout.link());
    assert_eq!(fs::read_to_string(&outside)?, "*.log\n");
    assert_eq!(
        fs::read_link(layout.checkout.join(".git/info/exclude"))?,
        outside
    );
    Ok(())
}

#[test]
fn an_exclude_folder_entry_that_is_not_a_file_is_left_alone() -> Result<()> {
    let layout = Layout::cargo()?;
    fs::create_dir_all(layout.checkout.join(".git/info/exclude"))?;

    assert!(layout.link());
    assert!(layout.checkout.join(".git/info/exclude").is_dir());
    Ok(())
}

#[test]
fn an_exclude_file_over_one_mebibyte_is_left_alone() -> Result<()> {
    let layout = Layout::cargo()?;
    fs::create_dir(layout.checkout.join(".git/info"))?;
    let exclude = layout.checkout.join(".git/info/exclude");
    let oversized = vec![b'#'; 1024 * 1024 + 1];
    fs::write(&exclude, &oversized)?;

    assert!(layout.link());
    assert_eq!(fs::read(&exclude)?, oversized);
    Ok(())
}

#[test]
fn an_exclude_file_of_exactly_one_mebibyte_is_appended() -> Result<()> {
    let layout = Layout::cargo()?;
    fs::create_dir(layout.checkout.join(".git/info"))?;
    let exclude = layout.checkout.join(".git/info/exclude");
    let mut bounded = vec![b'#'; 1024 * 1024 - 1];
    bounded.push(b'\n');
    fs::write(&exclude, &bounded)?;

    assert!(layout.link());
    bounded.extend_from_slice(b"/target\n");
    assert_eq!(fs::read(&exclude)?, bounded);
    Ok(())
}

#[test]
fn the_registration_effect_links_with_its_bound_build_root() -> Result<()> {
    let layout = Layout::cargo()?;
    let effects = CheckoutRegistrationEffects::new(layout.build.clone());

    effects.link_cargo_target(&layout.checkout, PROJECT);
    effects.warn("Checkout for project demo was not registered");

    assert_eq!(
        fs::read_link(layout.target()).ok(),
        Some(layout.desired(PROJECT))
    );
    Ok(())
}

/// The warn-level lines `run` logs, as Python's `logger.warning` calls in
/// `link_checkout_cargo_target` and `exclude_checkout_target` would.
fn warnings<T>(run: impl FnOnce() -> T) -> (T, Vec<String>) {
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let value = tracing::subscriber::with_default(subscriber, run);
    let lines = logs
        .lines()
        .into_iter()
        .filter(|line| line.contains("WARN"))
        .collect();
    (value, lines)
}

#[test]
fn a_clean_link_logs_no_warning() -> Result<()> {
    let layout = Layout::cargo()?;

    let (linked, warned) = warnings(|| layout.link());

    assert!(linked);
    assert_eq!(warned, Vec::<String>::new());
    Ok(())
}

/// Python debug-logs a foreign link and warns about nothing.
#[test]
fn a_foreign_link_logs_no_warning() -> Result<()> {
    let layout = Layout::cargo()?;
    let foreign = layout.root.join("hand-made");
    fs::create_dir(&foreign)?;
    symlink(&foreign, layout.target())?;

    let (linked, warned) = warnings(|| layout.link());

    assert!(!linked);
    assert_eq!(warned, Vec::<String>::new());
    Ok(())
}

/// cargo_target.py:283 "Failed to link Cargo target"; the event names the step and
/// the error kind, never the checkout path.
#[test]
fn a_failed_link_logs_one_warning() -> Result<()> {
    let layout = Layout::cargo()?;
    fs::write(&layout.build, "a file where the build root belongs")?;

    let (linked, warned) = warnings(|| layout.link());

    assert!(!linked);
    let [line] = warned.as_slice() else {
        panic!("expected one warning, got {warned:?}");
    };
    assert!(line.contains("checkout Cargo target link failed"), "{line}");
    assert!(
        !line.contains(&*layout.checkout.to_string_lossy()),
        "{line}"
    );
    Ok(())
}

/// cargo_target.py:309 "Failed to exclude the checkout target link"; the link
/// still counts.
#[test]
fn a_failed_exclude_logs_one_warning() -> Result<()> {
    let layout = Layout::cargo()?;
    fs::create_dir_all(layout.checkout.join(".git/info/exclude"))?;

    let (linked, warned) = warnings(|| layout.link());

    assert!(linked);
    let [line] = warned.as_slice() else {
        panic!("expected one warning, got {warned:?}");
    };
    assert!(line.contains("checkout target exclude failed"), "{line}");
    assert!(
        !line.contains(&*layout.checkout.to_string_lossy()),
        "{line}"
    );
    Ok(())
}

/// The registration writer's warnings are operator text, logged as Python logs them.
#[test]
fn the_registration_effect_logs_its_warning() -> Result<()> {
    let layout = Layout::cargo()?;
    let effects = CheckoutRegistrationEffects::new(layout.build.clone());

    let ((), warned) = warnings(|| effects.warn("Refused stale marker refresh at /x"));

    let [line] = warned.as_slice() else {
        panic!("expected one warning, got {warned:?}");
    };
    assert!(
        line.contains("Refused stale marker refresh at /x"),
        "{line}"
    );
    Ok(())
}
