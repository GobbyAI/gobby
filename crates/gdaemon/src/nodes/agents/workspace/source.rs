use std::fs;
use std::num::NonZeroU32;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, ensure};
use gobby_core::checkout_paths::Target;
use uuid::Uuid;

use crate::nodes::agents::checkouts::held_marker_project;

/// Local directory custody for a source checkout selected by registration.
pub struct HeldSource {
    root: PathBuf,
    directory: OwnedFd,
}

impl HeldSource {
    /// The caller supplies the registered root and project for the selected source.
    pub fn open(
        registered_root: &Path,
        project: Uuid,
        requested: &Path,
        marker_limit: NonZeroU32,
    ) -> Result<Self> {
        let requested = fs::canonicalize(requested).context("resolve requested source checkout")?;
        let root =
            fs::canonicalize(registered_root).context("resolve registered source checkout")?;
        let relative = requested
            .strip_prefix(&root)
            .context("source checkout is outside its registration")?;
        let directory = Target::hold_root(&root)
            .map_err(|error| anyhow!("hold source checkout directory: {error:?}"))?;

        for ancestor in relative.ancestors() {
            let marker = ancestor.join(".gobby/project.json");
            let marker_project = held_marker_project(&directory, &marker, marker_limit)
                .map_err(|error| anyhow!("read source checkout project marker: {error:?}"))?;
            if let Some(marker_project) = marker_project {
                ensure!(
                    ancestor.as_os_str().is_empty() && marker_project.parse::<Uuid>()? == project,
                    "source checkout's first project marker does not match its registration"
                );
                return Ok(Self { root, directory });
            }
        }
        Err(anyhow!("source checkout has no project marker"))
    }

    /// Return the original descriptor after checking that its registered name still identifies it.
    pub fn confirm(self) -> Result<OwnedFd> {
        Target::resolve_held(&self.directory, &self.root, ".")
            .map_err(|error| anyhow!("confirm source checkout directory: {error:?}"))?;
        Ok(self.directory)
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::os::unix::fs::{MetadataExt as _, symlink};
    use std::path::PathBuf;

    use anyhow::ensure;
    use gobby_core::git_checkout::clean_git;

    use super::*;

    struct Fixture {
        _temp: tempfile::TempDir,
        root: PathBuf,
        project: Uuid,
    }

    impl Fixture {
        fn new() -> Result<Self> {
            let temp = tempfile::tempdir()?;
            let root = temp.path().canonicalize()?.join("source");
            let project = Uuid::from_u128(1);
            fs::create_dir_all(root.join(".gobby"))?;
            fs::write(
                root.join(".gobby/project.json"),
                serde_json::to_vec(&serde_json::json!({"id": project}))?,
            )?;
            let output = clean_git()
                .into_std()
                .current_dir(&root)
                .args(["init", "-q"])
                .output()?;
            ensure!(
                output.status.success(),
                "git init failed: {:?}",
                output.stderr
            );
            Ok(Self {
                _temp: temp,
                root,
                project,
            })
        }

        fn open(&self, requested: &Path) -> Result<HeldSource> {
            HeldSource::open(
                &self.root,
                self.project,
                requested,
                NonZeroU32::new(1024).unwrap(),
            )
        }

        fn assert_root(&self, opened: HeldSource) -> Result<()> {
            let held = File::from(opened.confirm()?).metadata()?;
            let named = fs::metadata(&self.root)?;
            assert_eq!((held.dev(), held.ino()), (named.dev(), named.ino()));
            Ok(())
        }
    }

    #[test]
    fn admitted_source_returns_the_project_root() -> Result<()> {
        let fixture = Fixture::new()?;
        fixture.assert_root(fixture.open(&fixture.root)?)
    }

    #[test]
    fn source_subdirectory_resolves_to_its_project_root() -> Result<()> {
        let fixture = Fixture::new()?;
        let nested = fixture.root.join("one/two");
        fs::create_dir_all(&nested)?;
        fixture.assert_root(fixture.open(&nested)?)
    }

    #[test]
    fn missing_source_path_is_refused() -> Result<()> {
        let fixture = Fixture::new()?;
        let missing = fixture.root.join("missing");
        assert!(
            fixture.open(&missing).is_err(),
            "accepted a missing source path"
        );
        Ok(())
    }

    #[test]
    fn missing_project_marker_is_refused() -> Result<()> {
        let fixture = Fixture::new()?;
        fs::remove_file(fixture.root.join(".gobby/project.json"))?;
        assert!(
            fixture.open(&fixture.root).is_err(),
            "accepted a source with no project marker"
        );
        Ok(())
    }

    #[test]
    fn dangling_project_marker_stops_the_walk() -> Result<()> {
        let fixture = Fixture::new()?;
        let nested = fixture.root.join("nested");
        fs::create_dir_all(nested.join(".gobby"))?;
        symlink("missing.json", nested.join(".gobby/project.json"))?;
        assert!(
            fixture.open(&nested).is_err(),
            "walk continued past a linked marker to the registered project"
        );
        Ok(())
    }
}
