use std::path::{Component, Path};

/// The largest source or project marker a checkout reader accepts.
pub const MAX_SOURCE_BYTES: usize = 2 * 1024 * 1024;

/// A confined source read could not safely return bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckoutSourceError {
    /// The source could not be resolved or read within this checkout.
    Unreadable,
    /// The source is not a regular, singly linked file.
    NotRegular,
}

/// At most `limit` bytes of the regular file `path` below `root`, read through directory
/// descriptors that never follow a link below `root`, as the confined `git apply` patch read
/// does. `None` only when a component is absent under that traversal, which is Python's missing
/// file. A link, a special or multiply linked file, or any other failure refuses.
pub fn read_checkout_source(
    root: &Path,
    path: &Path,
    limit: usize,
) -> Result<Option<Vec<u8>>, CheckoutSourceError> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| CheckoutSourceError::Unreadable)?;
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => parts.push(part),
            _ => return Err(CheckoutSourceError::Unreadable),
        }
    }
    read_without_following(root, &parts, limit)
}

#[cfg(unix)]
fn read_without_following(
    root: &Path,
    parts: &[&std::ffi::OsStr],
    limit: usize,
) -> Result<Option<Vec<u8>>, CheckoutSourceError> {
    use rustix::fs::{CWD, FileType, Mode, OFlags, fstat, openat};
    use rustix::io::Errno;
    use std::io::Read as _;
    let absent = |error: Errno| {
        if error == Errno::NOENT {
            Ok(None)
        } else {
            Err(CheckoutSourceError::Unreadable)
        }
    };
    let Some((leaf, parents)) = parts.split_last() else {
        return Err(CheckoutSourceError::Unreadable);
    };
    let directory = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let mut parent =
        openat(CWD, root, directory, Mode::empty()).map_err(|_| CheckoutSourceError::Unreadable)?;
    for part in parents {
        parent = match openat(&parent, *part, directory | OFlags::NOFOLLOW, Mode::empty()) {
            Ok(child) => child,
            Err(error) => return absent(error),
        };
    }
    let leaf_flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = match openat(&parent, *leaf, leaf_flags, Mode::empty()) {
        Ok(file) => file,
        Err(error) => return absent(error),
    };
    let status = fstat(&file).map_err(|_| CheckoutSourceError::Unreadable)?;
    if FileType::from_raw_mode(status.st_mode) != FileType::RegularFile || status.st_nlink != 1 {
        return Err(CheckoutSourceError::NotRegular);
    }
    let mut raw = Vec::new();
    std::fs::File::from(file)
        .take(limit as u64)
        .read_to_end(&mut raw)
        .map_err(|_| CheckoutSourceError::Unreadable)?;
    Ok(Some(raw))
}

/// Without `O_NOFOLLOW` directory descriptors the confined read cannot be proven.
#[cfg(not(unix))]
fn read_without_following(
    _root: &Path,
    _parts: &[&std::ffi::OsStr],
    _limit: usize,
) -> Result<Option<Vec<u8>>, CheckoutSourceError> {
    Err(CheckoutSourceError::Unreadable)
}
