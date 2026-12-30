#[cfg(not(unix))]
use std::path::{Path, PathBuf};

#[cfg(not(unix))]
use anyhow::Result;

#[cfg(unix)]
pub(super) use unix::Publication;

#[cfg(not(unix))]
pub(super) enum Publication {}

#[cfg(not(unix))]
impl Publication {
    pub(super) fn write(_: &Path, _: i64, _: &[u8]) -> Result<Self> {
        anyhow::bail!("descriptor-relative report publication is unavailable")
    }

    pub(super) fn path(&self) -> &Path {
        match *self {}
    }

    pub(super) fn retain(self) -> PathBuf {
        match self {}
    }
}

#[cfg(unix)]
mod unix {
    use std::fs::File;
    use std::io::Write;
    use std::path::{Component, Path, PathBuf};

    use anyhow::{Result, ensure};
    use rustix::fd::OwnedFd;
    use rustix::fs::{self, AtFlags, Mode, OFlags};
    use rustix::io::Errno;
    use uuid::Uuid;

    const DIR: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);

    pub(in super::super) struct Publication {
        directory: OwnedFd,
        final_path: PathBuf,
        staging: Option<String>,
        target: Option<String>,
    }

    impl Publication {
        pub(in super::super) fn write(checkout: &Path, id: i64, bytes: &[u8]) -> Result<Self> {
            ensure!(checkout.is_absolute(), "report checkout is not absolute");
            let mut directory = fs::open("/", DIR, Mode::empty())?;
            for component in checkout.components().skip(1) {
                let Component::Normal(name) = component else {
                    anyhow::bail!("invalid report checkout component");
                };
                directory = fs::openat(&directory, name, DIR, Mode::empty())?;
            }
            for component in [".gobby", "reports"] {
                match fs::mkdirat(&directory, component, Mode::from_raw_mode(0o700)) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(error) => return Err(error.into()),
                }
                directory = fs::openat(&directory, component, DIR, Mode::empty())?;
            }
            let unique = Uuid::new_v4().simple();
            let staging = format!(".status-report-{unique}.tmp");
            let target = format!("status-report-{id}-{unique}.md");
            let stage = fs::openat(
                &directory,
                staging.as_str(),
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o600),
            )?;
            let mut publication = Self {
                directory,
                final_path: checkout.join(".gobby/reports").join(&target),
                staging: Some(staging.clone()),
                target: None,
            };
            let mut file = File::from(stage);
            file.write_all(bytes)?;
            let original = fs::fstat(&file)?;
            fs::linkat(
                &publication.directory,
                staging.as_str(),
                &publication.directory,
                target.as_str(),
                AtFlags::empty(),
            )?;
            publication.target = Some(target.clone());
            let published = fs::statat(
                &publication.directory,
                target.as_str(),
                AtFlags::SYMLINK_NOFOLLOW,
            )?;
            ensure!(
                published.st_dev == original.st_dev && published.st_ino == original.st_ino,
                "report staging file changed before publication"
            );
            fs::unlinkat(&publication.directory, staging.as_str(), AtFlags::empty())?;
            publication.staging = None;
            Ok(publication)
        }

        pub(in super::super) fn path(&self) -> &Path {
            &self.final_path
        }

        pub(in super::super) fn retain(mut self) -> PathBuf {
            self.target = None;
            std::mem::take(&mut self.final_path)
        }
    }

    impl Drop for Publication {
        fn drop(&mut self) {
            for name in [self.staging.as_deref(), self.target.as_deref()]
                .into_iter()
                .flatten()
            {
                let _ = fs::unlinkat(&self.directory, name, AtFlags::empty());
            }
        }
    }
}
