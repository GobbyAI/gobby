//! Windows cache sidecars use the same names as the Unix cache and pin the opened entry.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::Path;

use gobby_core::durable_file::{FileLock, try_exclusive_lock};
use gobby_core::files_home::{WindowsCacheDir, cache_component};

use super::{CacheLock, LOCK_RETRY, LockSite, invalid};

pub(super) struct CacheBoundary {
    directory: WindowsCacheDir,
    file: File,
}

pub(super) fn validate_lock_path(path: &Path, name: &str) -> io::Result<()> {
    WindowsCacheDir::validate_path(path)?;
    cache_component(OsStr::new(name))?;
    // The ordinary root helper joins one native component at a time. Compare against
    // the original spelling so Path's component parsing cannot hide a separator or dot.
    if path.parent().ok_or_else(invalid)?.join(name).as_os_str() != path.as_os_str() {
        return Err(invalid());
    }
    Ok(())
}

pub(super) fn open_lock_file(site: &LockSite) -> io::Result<CacheBoundary> {
    validate_lock_path(&site.cache, "cache")?;
    let home = WindowsCacheDir::hold_home(site.cache.parent().ok_or_else(invalid)?)?;
    let directory = home
        .open_child(OsStr::new("cache"))?
        .open_child(OsStr::new(&site.child))?;
    open_in(&directory, &site.name)
}

pub(crate) fn lock_namespace_in(namespace: &WindowsCacheDir) -> io::Result<CacheLock> {
    open_in(namespace, ".namespace.lock")?.lock_blocking()
}

pub(crate) fn lock_root_in(namespace: &WindowsCacheDir, name: &str) -> io::Result<CacheLock> {
    cache_component(OsStr::new(name))?;
    open_in(namespace, &format!(".{name}.gobby-root.lock"))?.lock_blocking()
}

fn open_in(directory: &WindowsCacheDir, name: &str) -> io::Result<CacheBoundary> {
    let file = directory.open_or_create_lock(OsStr::new(name))?;
    Ok(CacheBoundary {
        directory: directory.clone(),
        file,
    })
}

impl CacheBoundary {
    fn finish(self) -> CacheLock {
        CacheLock {
            _held: FileLock::from_locked(self.file),
            _boundary: self.directory,
        }
    }

    pub(super) fn lock_blocking(self) -> io::Result<CacheLock> {
        while !try_exclusive_lock(&self.file)? {
            std::thread::sleep(LOCK_RETRY);
        }
        Ok(self.finish())
    }

    pub(super) async fn lock_async(self) -> io::Result<CacheLock> {
        while !try_exclusive_lock(&self.file)? {
            tokio::time::sleep(LOCK_RETRY).await;
        }
        Ok(self.finish())
    }
}
