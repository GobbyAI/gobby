//! Confined filesystem observations shared by landed import and reload.

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::{Root, Selection};

#[cfg(unix)]
pub(super) type Directory = std::os::fd::OwnedFd;
#[cfg(windows)]
pub(super) type Directory = Root;

#[cfg(unix)]
mod unix {
    use std::fs;
    use std::io::{self, Read};
    use std::os::fd::OwnedFd;
    use std::path::{Path, PathBuf};

    use gobby_core::checkout_paths::{Child, PathError, Target, children};

    const GIT_POINTER_LIMIT: u64 = 8192;

    pub(crate) struct Root(PathBuf);

    impl Root {
        pub(crate) fn open(path: &Path) -> Self {
            Self(path.to_path_buf())
        }

        pub(crate) fn directory(
            &self,
            path: &Path,
            skip_file: bool,
        ) -> Result<Option<OwnedFd>, &'static str> {
            let path = path.to_str().ok_or("Invalid workflow path")?;
            match Target::resolve(&self.0, path).and_then(Target::directory) {
                Ok(directory) => Ok(Some(directory)),
                // Only positively observed absence permits an empty scan.
                Err(PathError::Missing)
                    if fs::symlink_metadata(self.0.join(path))
                        .is_err_and(|error| error.kind() == io::ErrorKind::NotFound) =>
                {
                    Ok(None)
                }
                Err(PathError::Missing)
                    if skip_file
                        && Target::resolve(&self.0, path)
                            .and_then(Target::file)
                            .is_ok() =>
                {
                    Ok(None)
                }
                Err(error) => Err(path_message(&error)),
            }
        }

        pub(crate) fn same_directory(_before: &OwnedFd, _after: &OwnedFd) -> bool {
            // Unix reload already checks continued directory admission.
            true
        }

        pub(crate) fn entries(&self, directory: &OwnedFd) -> Result<Vec<Child>, &'static str> {
            let mut entries =
                children(directory).map_err(|_| "Could not list workflow directory")?;
            entries.sort_unstable_by(|left, right| left.name.cmp(&right.name));
            Ok(entries)
        }

        pub(crate) fn name(entry: &Child) -> &std::ffi::OsStr {
            &entry.name
        }

        pub(crate) fn read_yaml(
            &self,
            _directory: &OwnedFd,
            path: &Path,
            entry: &Child,
        ) -> Result<Option<String>, &'static str> {
            let requested = path.to_str().ok_or("Invalid workflow path")?;
            let target =
                Target::resolve(&self.0, requested).map_err(|error| path_message(&error))?;
            if entry.is_dir() {
                return Ok(None);
            }
            let mut file = match target.open_file() {
                Ok(file) => file,
                // A listed link may be skipped only when its confined leaf is absent.
                Err(PathError::Missing)
                    if entry.is_link()
                        && Target::resolve(&self.0, requested).is_ok_and(Target::is_absent) =>
                {
                    return Ok(None);
                }
                Err(error) => return Err(path_message(&error)),
            };
            let mut text = String::new();
            file.read_to_string(&mut text)
                .map_err(|_| "Could not read workflow YAML")?;
            Ok(Some(text))
        }
    }

    pub(crate) fn git_pointer(root: &Path, name: &str) -> Option<String> {
        let file = Target::resolve(root, name).ok()?.open_file().ok()?;
        let mut pointer = String::new();
        let read = file
            .take(GIT_POINTER_LIMIT + 1)
            .read_to_string(&mut pointer)
            .ok()?;
        (read as u64 <= GIT_POINTER_LIMIT).then_some(pointer)
    }

    fn path_message(error: &PathError) -> &'static str {
        match error {
            PathError::Outside => {
                "Workflow path escapes the trusted root or changed during resolution"
            }
            PathError::Missing => "Workflow path unavailable",
            PathError::Denied | PathError::Unopened(_) => "Could not open workflow path",
        }
    }
}

#[cfg(unix)]
pub(crate) use unix::{Root, git_pointer};
