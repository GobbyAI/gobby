//! Local custody of a managed workspace directory starts when its descriptor is opened.
//! A record without a witness cannot reveal a replacement that predates that open.

use std::fs::File;
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use gobby_core::checkout_paths::Target;

use super::{WorkspaceRecord, owned_workspace_path};

/// The directory selected by a local workspace record, held until use.
pub struct HeldWorkspace {
    path: PathBuf,
    directory: File,
}

impl HeldWorkspace {
    pub fn open(project_id: &str, workspace: &WorkspaceRecord, home: &Path) -> Result<Self> {
        ensure!(
            workspace.path.is_absolute(),
            "workspace path must be absolute"
        );
        let (mode, path) = owned_workspace_path(project_id, &workspace.path, home)?;
        ensure!(
            mode == workspace.mode,
            "workspace path does not match its mode"
        );
        let directory = open_directory(&path)?;
        if workspace.created
            && let Some(witness) = &workspace.removal_witness
        {
            ensure!(
                witness.names_held_checkout(&path, &directory),
                "workspace directory does not match its creation witness"
            );
        }
        let held = Self { path, directory };
        held.check_name()?;
        Ok(held)
    }

    /// Return the original descriptor after confirming its canonical name at use.
    pub fn confirm(self) -> Result<OwnedFd> {
        self.check_name()?;
        Ok(self.directory.into())
    }

    fn check_name(&self) -> Result<()> {
        let held = self.directory.metadata().context("stat held workspace")?;
        let named = open_directory(&self.path)?
            .metadata()
            .context("stat workspace name")?;
        ensure!(
            (held.dev(), held.ino()) == (named.dev(), named.ino()),
            "workspace path no longer names the held directory"
        );
        Ok(())
    }
}

fn open_directory(path: &Path) -> Result<File> {
    Target::hold_root(path)
        .map(File::from)
        .map_err(|error| anyhow::anyhow!("hold workspace directory: {error:?}"))
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::os::unix::fs::{MetadataExt, symlink};
    use std::path::PathBuf;

    use anyhow::ensure;
    use gobby_core::checkout_admission::{Kind, removal::Witness};
    use gobby_core::git_checkout::clean_git;

    use super::*;
    use crate::nodes::agents::workspace::WorkspaceMode;

    const PROJECT: &str = "project";

    struct Fixture {
        _temp: tempfile::TempDir,
        home: PathBuf,
        record: WorkspaceRecord,
    }

    impl Fixture {
        fn new() -> Result<Self> {
            let temp = tempfile::tempdir()?;
            let root = temp.path().canonicalize()?;
            let home = root.join("home");
            let path = home.join("clones").join(PROJECT).join("workspace");
            fs::create_dir_all(&path)?;
            Ok(Self {
                _temp: temp,
                home,
                record: WorkspaceRecord {
                    mode: WorkspaceMode::Clone,
                    path,
                    branch_name: "topic".into(),
                    base_branch: None,
                    source_root: root.join("source"),
                    reused: true,
                    created: false,
                    removal_witness: None,
                    stale_removal: None,
                },
            })
        }

        fn hold(&self) -> Result<HeldWorkspace> {
            HeldWorkspace::open(PROJECT, &self.record, &self.home)
        }

        fn witness_creation(&mut self) -> Result<()> {
            fs::create_dir(&self.record.source_root)?;
            for root in [&self.record.path, &self.record.source_root] {
                let output = clean_git()
                    .into_std()
                    .current_dir(root)
                    .args(["init", "-q"])
                    .output()?;
                ensure!(
                    output.status.success(),
                    "git init failed: {:?}",
                    output.stderr
                );
            }
            self.record.reused = false;
            self.record.created = true;
            self.record.removal_witness = Some(Witness::observe(
                Kind::Clone,
                &self.record.path,
                &self.record.source_root,
                None,
                None,
            )?);
            Ok(())
        }
    }

    #[test]
    fn reused_workspace_without_witness_returns_the_held_directory() -> Result<()> {
        let fixture = Fixture::new()?;
        let directory = File::from(fixture.hold()?.confirm()?);
        let expected = fs::metadata(&fixture.record.path)?;
        fs::rename(
            &fixture.record.path,
            fixture.record.path.with_extension("old"),
        )?;
        fs::create_dir(&fixture.record.path)?;
        let held = directory.metadata()?;
        assert_eq!((held.dev(), held.ino()), (expected.dev(), expected.ino()));
        Ok(())
    }

    #[test]
    fn workspace_replaced_after_open_is_refused() -> Result<()> {
        let fixture = Fixture::new()?;
        let held = fixture.hold()?;
        fs::rename(
            &fixture.record.path,
            fixture.record.path.with_extension("old"),
        )?;
        fs::create_dir(&fixture.record.path)?;
        assert!(held.confirm().is_err(), "accepted a replaced workspace");
        Ok(())
    }

    #[test]
    fn workspace_parent_replaced_after_open_is_refused() -> Result<()> {
        let fixture = Fixture::new()?;
        let held = fixture.hold()?;
        let parent = fixture.home.join("clones").join(PROJECT);
        let old = parent.with_extension("old");
        fs::rename(&parent, &old)?;
        symlink(&old, &parent)?;
        assert!(
            held.confirm().is_err(),
            "accepted a replaced workspace parent"
        );
        Ok(())
    }

    #[test]
    fn created_workspace_with_matching_witness_is_admitted() -> Result<()> {
        let mut fixture = Fixture::new()?;
        fixture.witness_creation()?;
        fixture.hold()?.confirm()?;
        Ok(())
    }

    #[test]
    fn created_workspace_with_stale_witness_is_refused() -> Result<()> {
        let mut fixture = Fixture::new()?;
        fixture.witness_creation()?;
        let old = fixture.record.path.with_extension("old");
        fs::rename(&fixture.record.path, &old)?;
        fs::create_dir(&fixture.record.path)?;
        fs::rename(old.join(".git"), fixture.record.path.join(".git"))?;
        assert!(fixture.hold().is_err(), "accepted a stale checkout witness");
        Ok(())
    }

    #[test]
    fn workspace_for_another_project_is_refused() -> Result<()> {
        let fixture = Fixture::new()?;
        assert!(HeldWorkspace::open("another-project", &fixture.record, &fixture.home).is_err());
        Ok(())
    }

    #[test]
    fn workspace_in_the_wrong_mode_root_is_refused() -> Result<()> {
        let mut fixture = Fixture::new()?;
        fixture.record.mode = WorkspaceMode::Worktree;
        assert!(fixture.hold().is_err());
        Ok(())
    }

    #[test]
    fn workspace_outside_the_managed_roots_is_refused() -> Result<()> {
        let mut fixture = Fixture::new()?;
        fixture.record.path = fixture.home.join("foreign");
        fs::create_dir(&fixture.record.path)?;
        assert!(fixture.hold().is_err());
        Ok(())
    }

    #[test]
    fn relative_workspace_path_is_refused() -> Result<()> {
        let mut fixture = Fixture::new()?;
        fixture.record.path = fixture.record.path.strip_prefix("/")?.to_owned();
        assert!(fixture.hold().is_err());
        Ok(())
    }
}
