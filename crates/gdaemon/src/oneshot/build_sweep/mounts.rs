use std::path::{Path, PathBuf};

use anyhow::{Result, ensure};

pub(super) fn read() -> Result<Vec<PathBuf>> {
    const ERROR: &str = "Cargo target mount points could not be checked";
    let mut paths = mount_paths().map_err(|_| anyhow::anyhow!(ERROR))?;
    ensure!(
        !paths.is_empty() && paths.iter().all(|path| path.is_absolute()),
        ERROR
    );
    paths.retain(|path| path != Path::new("/"));
    Ok(paths)
}

#[cfg(target_os = "linux")]
fn mount_paths() -> Result<Vec<PathBuf>> {
    use std::os::unix::ffi::OsStrExt;

    std::fs::read("/proc/self/mountinfo")?
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| {
            let path = line
                .split(|byte| *byte == b' ')
                .nth(4)
                .ok_or_else(|| anyhow::anyhow!("missing mount path"))?;
            let mut remaining = path;
            let mut decoded = Vec::with_capacity(path.len());
            while let Some((&byte, rest)) = remaining.split_first() {
                if byte != b'\\' {
                    decoded.push(byte);
                    remaining = rest;
                    continue;
                }
                let Some((octal, tail)) = rest.split_at_checked(3) else {
                    anyhow::bail!("invalid mount escape");
                };
                decoded.push(u8::from_str_radix(std::str::from_utf8(octal)?, 8)?);
                remaining = tail;
            }
            Ok(PathBuf::from(std::ffi::OsStr::from_bytes(&decoded)))
        })
        .collect()
}

#[cfg(target_os = "macos")]
fn mount_paths() -> Result<Vec<PathBuf>> {
    use std::ffi::{CStr, OsStr};
    use std::mem::{MaybeUninit, size_of};
    use std::os::unix::ffi::OsStrExt;

    // SAFETY: The null buffer and zero length ask getfsstat for the required entry count.
    let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    ensure!(count > 0, "mount table unavailable");
    let mut mounts = Vec::<MaybeUninit<libc::statfs>>::with_capacity(usize::try_from(count)? + 16);
    let bytes = i32::try_from(mounts.capacity() * size_of::<libc::statfs>())?;
    // SAFETY: mounts has bytes of writable, aligned storage. getfsstat returns the
    // number of initialized records and leaves the storage owned by this function.
    let count = unsafe { libc::getfsstat(mounts.as_mut_ptr().cast(), bytes, libc::MNT_NOWAIT) };
    ensure!(
        count > 0 && usize::try_from(count)? < mounts.capacity(),
        "mount table changed during read"
    );
    // SAFETY: The successful call filled the returned number of statfs records.
    unsafe { mounts.set_len(usize::try_from(count)?) };
    mounts
        .into_iter()
        .map(|mount| {
            // SAFETY: getfsstat initialized this record. The byte view covers the fixed-size name array.
            let mount = unsafe { mount.assume_init() };
            let name = unsafe {
                std::slice::from_raw_parts(
                    mount.f_mntonname.as_ptr().cast::<u8>(),
                    mount.f_mntonname.len(),
                )
            };
            Ok(PathBuf::from(OsStr::from_bytes(
                CStr::from_bytes_until_nul(name)?.to_bytes(),
            )))
        })
        .collect()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn mount_paths() -> Result<Vec<PathBuf>> {
    anyhow::bail!("mount table unavailable")
}
