use std::num::NonZeroU32;
use std::os::fd::OwnedFd;
use std::path::Path;

use anyhow::Result;
use gobby_core::checkout_paths::Target;
use uuid::Uuid;

/// Local directory custody for a source checkout selected by registration.
pub struct HeldSource(OwnedFd);

impl HeldSource {
    pub fn open(
        _registered_root: &Path,
        _project: Uuid,
        requested: &Path,
        _marker_limit: NonZeroU32,
    ) -> Result<Self> {
        Target::hold_root(requested)
            .map(Self)
            .map_err(|error| anyhow::anyhow!("hold source checkout directory: {error:?}"))
    }

    pub fn confirm(self) -> Result<OwnedFd> {
        Ok(self.0)
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::os::unix::fs::MetadataExt as _;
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
}
