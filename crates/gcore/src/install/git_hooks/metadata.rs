use std::fs::{File, FileTimes};
use std::io;

pub(super) fn preserve(source: &File, destination: &File) -> io::Result<()> {
    let metadata = source.metadata()?;
    destination.set_times(
        FileTimes::new()
            .set_accessed(metadata.accessed()?)
            .set_modified(metadata.modified()?),
    )?;
    copy_attributes(source, destination)?;
    destination.set_permissions(metadata.permissions())?;
    copy_flags(source, destination)
}

pub(super) fn prepare_replacement(
    source: Option<&File>,
    destination: &File,
    executable: bool,
) -> io::Result<()> {
    let mut permissions = if let Some(source) = source {
        replacement_attributes(source, destination)?;
        source.metadata()?.permissions()
    } else {
        destination.metadata()?.permissions()
    };
    #[cfg(unix)]
    if executable {
        use std::os::unix::fs::PermissionsExt;
        permissions.set_mode(permissions.mode() | 0o111);
    }
    #[cfg(not(unix))]
    let _ = (&mut permissions, executable);
    destination.set_permissions(permissions)?;
    if let Some(source) = source {
        copy_flags(source, destination)?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn replacement_attributes(source: &File, destination: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    // Python rewrites the existing inode and leaves these attributes intact.
    // SAFETY: both regular file descriptors remain open, and null selects the default state.
    let result = unsafe {
        libc::fcopyfile(
            source.as_raw_fd(),
            destination.as_raw_fd(),
            std::ptr::null_mut(),
            libc::COPYFILE_ACL | libc::COPYFILE_XATTR,
        )
    };
    if result == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::Unsupported {
        return Ok(());
    }
    Err(error)
}

#[cfg(not(target_os = "macos"))]
fn replacement_attributes(source: &File, destination: &File) -> io::Result<()> {
    copy_attributes(source, destination)
}

#[cfg(target_os = "macos")]
pub(super) fn copy_flags(source: &File, destination: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    let flags = rustix::fs::fstat(source)?.st_flags;
    if flags == 0 {
        return Ok(());
    }
    // SAFETY: destination owns the live descriptor, and flags came from a regular file.
    let result = unsafe { libc::fchflags(destination.as_raw_fd(), flags) };
    if result == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::Unsupported {
        return Ok(());
    }
    Err(error)
}

#[cfg(not(target_os = "macos"))]
pub(super) fn copy_flags(_source: &File, _destination: &File) -> io::Result<()> {
    Ok(())
}

#[cfg(target_os = "linux")]
fn copy_attributes(source: &File, destination: &File) -> io::Result<()> {
    use rustix::fs::{XattrFlags, fgetxattr, flistxattr, fsetxattr};
    use rustix::io::Errno;

    // On Linux, a zero-length buffer queries the required size.
    let list = || {
        let mut names = vec![0; flistxattr(source, &mut [0_u8; 0])?];
        let count = flistxattr(source, names.as_mut_slice())?;
        if count > names.len() {
            return Err(Errno::RANGE);
        }
        names.truncate(count);
        Ok::<_, Errno>(names)
    };
    let names = match list() {
        Ok(names) => names,
        Err(Errno::NOTSUP | Errno::NODATA | Errno::INVAL) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for name in names
        .split(|&byte| byte == 0)
        .filter(|name| !name.is_empty())
    {
        let copy = || {
            let mut value = vec![0; fgetxattr(source, name, &mut [0_u8; 0])?];
            let count = fgetxattr(source, name, value.as_mut_slice())?;
            let value = value.get(..count).ok_or(Errno::RANGE)?;
            fsetxattr(destination, name, value, XattrFlags::empty())
        };
        match copy() {
            Ok(()) | Err(Errno::PERM | Errno::NOTSUP | Errno::NODATA | Errno::INVAL) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn copy_attributes(_source: &File, _destination: &File) -> io::Result<()> {
    // On macOS, Python's shutil._copyxattr is a no-op.
    Ok(())
}
