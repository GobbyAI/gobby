//! Process identity for a live, non-zombie gterm or its content-pinned image.
//! Identity is read in-process. The macOS libproc calls are the crate's only
//! unsafe code.
#![allow(unsafe_code)]

use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read};
#[cfg(target_os = "macos")]
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
#[cfg(not(target_os = "macos"))]
use std::path::PathBuf;

use sha2::{Digest, Sha256};

use super::{HostFailure, pre_io};

#[cfg(test)]
mod tests;

const HOST_NAME: &str = "gterm";
const PIN_PREFIX: &str = "gterm-";
const IMAGES_DIR: &str = "gterm-images";

pub(super) async fn process_is_host(pid: u32, socket_dir: &Path) -> Result<bool, HostFailure> {
    // Pid 0 and pids past i32::MAX never name a host process.
    match i32::try_from(pid) {
        Ok(pid) if pid > 0 => identity(pid, socket_dir).await,
        _ => Ok(false),
    }
}

/// Start fingerprint of the live process `pid`; a reused PID reports a different one.
/// `None` when no such process exists.
pub(super) fn process_start_fingerprint(pid: u32) -> Result<Option<u64>, HostFailure> {
    // Pid 0 and pids past i32::MAX never name a live process.
    match i32::try_from(pid) {
        Ok(pid) if pid > 0 => start_fingerprint(pid),
        _ => Ok(None),
    }
}

/// Process start time in microseconds, which exec leaves unchanged.
#[cfg(target_os = "macos")]
fn start_fingerprint(pid: i32) -> Result<Option<u64>, HostFailure> {
    Ok(bsdinfo(pid)?.map(|info| {
        info.pbi_start_tvsec
            .saturating_mul(1_000_000)
            .saturating_add(info.pbi_start_tvusec)
    }))
}

/// The BSD process record for `pid`; `None` when no such process exists.
#[cfg(target_os = "macos")]
fn bsdinfo(pid: i32) -> Result<Option<libc::proc_bsdinfo>, HostFailure> {
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: proc_bsdinfo is a plain C struct, so all-zero bytes are a valid value.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is writable, lives through the call, and `size` is its exact size.
    let read =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    if read <= 0 {
        // `absent_or_failure` is Ok only for an absent process.
        return absent_or_failure(std::io::Error::last_os_error()).map(|_| None);
    }
    if read != size {
        return Err(HostFailure::PreAdoptionIo(format!(
            "process info read {read} of {size} bytes"
        )));
    }
    Ok(Some(info))
}

/// Reads the exec-time command name, which survives promotion replacing or
/// unlinking the running host's executable.
#[cfg(target_os = "macos")]
async fn identity(pid: i32, socket_dir: &Path) -> Result<bool, HostFailure> {
    /// `SZOMB` in `<sys/proc.h>`.
    const SZOMB: u32 = 5;

    let Some(info) = bsdinfo(pid)? else {
        return Ok(false);
    };
    if info.pbi_status == SZOMB {
        return Ok(false);
    }
    // p_comm fills MAXCOMLEN bytes and is NUL-terminated only when shorter.
    let comm = info.pbi_comm.map(|byte| byte as u8);
    let name = comm.split(|byte| *byte == 0).next().unwrap_or_default();
    if name == HOST_NAME.as_bytes() {
        return Ok(true);
    }
    if !name.starts_with(PIN_PREFIX.as_bytes()) {
        return Ok(false);
    }
    let name = name.to_vec();
    let images_dir = socket_dir.join(IMAGES_DIR);
    check_pin(move || verify_macos_pin(pid, &images_dir, &name)).await
}

#[cfg(not(target_os = "macos"))]
async fn identity(pid: i32, socket_dir: &Path) -> Result<bool, HostFailure> {
    let stat = match tokio::fs::read_to_string(format!("/proc/{pid}/stat")).await {
        Ok(stat) => stat,
        Err(error) => return absent_or_failure(error),
    };
    // `pid (comm) state ...`; comm may itself contain parentheses.
    let (Some(open), Some(close)) = (stat.find('('), stat.rfind(')')) else {
        return Err(HostFailure::PidMismatch);
    };
    let (Some(comm), Some(state)) = (
        stat.get(open + 1..close),
        stat.get(close + 1..)
            .and_then(|rest| rest.trim_start().chars().next()),
    ) else {
        return Err(HostFailure::PidMismatch);
    };
    if state == 'Z' {
        return Ok(false);
    }
    if comm == HOST_NAME {
        return Ok(true);
    }
    if !comm.starts_with(PIN_PREFIX) {
        return Ok(false);
    }

    let proc_exe = PathBuf::from(format!("/proc/{pid}/exe"));
    let path = match tokio::fs::read_link(&proc_exe).await {
        Ok(path) => path,
        Err(error) => return absent_or_failure(error),
    };
    let images_dir = socket_dir.join(IMAGES_DIR);
    check_pin(move || {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Ok(false);
        };
        let Some(digest) = name.to_str().and_then(pin_digest) else {
            return Ok(false);
        };
        let canonical_pin = match (fs::canonicalize(parent), fs::canonicalize(images_dir)) {
            (Ok(parent), Ok(images_dir)) if parent == images_dir => images_dir.join(name),
            (Err(error), _) | (_, Err(error)) if error.kind() != io::ErrorKind::NotFound => {
                return Err(error);
            }
            _ => return Ok(false),
        };
        verify_procfs_pin(&proc_exe, &canonical_pin, digest)
    })
    .await
}

#[cfg(not(target_os = "macos"))]
fn verify_procfs_pin(proc_exe: &Path, pin: &Path, digest: &str) -> io::Result<bool> {
    let live_file = fs::File::open(proc_exe)?;
    let live = live_file.metadata()?;
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(pin)
    {
        Ok(file) => file,
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => return Ok(false),
        Err(error) => return Err(error),
    };
    let pinned = file.metadata()?;
    if !pinned.is_file() || (pinned.dev(), pinned.ino()) != (live.dev(), live.ino()) {
        return Ok(false);
    }
    digest_matches(file, digest)
}

async fn check_pin(
    verify: impl FnOnce() -> io::Result<bool> + Send + 'static,
) -> Result<bool, HostFailure> {
    let result = tokio::task::spawn_blocking(verify)
        .await
        .map_err(|error| HostFailure::PreAdoptionIo(error.to_string()))?;
    match result {
        Ok(verified) => Ok(verified),
        Err(error) => absent_or_failure(error),
    }
}

fn pin_digest(name: &str) -> Option<&str> {
    let digest = name.strip_prefix(PIN_PREFIX)?;
    (digest.len() == 64
        && digest
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')))
    .then_some(digest)
}

#[cfg(target_os = "macos")]
fn verify_macos_pin(pid: i32, images_dir: &Path, comm: &[u8]) -> io::Result<bool> {
    let mut path = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the buffer is writable for the full length passed to libproc.
    let read = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
    if read <= 0 {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::NotFound {
            Ok(false)
        } else {
            Err(error)
        };
    }
    let text_path = std::ffi::CStr::from_bytes_until_nul(&path).map_err(io::Error::other)?;
    #[cfg(test)]
    eprintln!("pid {pid} proc_pidpath: {}", text_path.to_string_lossy());
    verify_reported_text(
        pid,
        Path::new(std::ffi::OsStr::from_bytes(text_path.to_bytes())),
        images_dir,
        comm,
    )
}

/// Verifies the executable the kernel reported for `pid` against a configured pin.
#[cfg(target_os = "macos")]
fn verify_reported_text(
    pid: i32,
    text_path: &Path,
    images_dir: &Path,
    comm: &[u8],
) -> io::Result<bool> {
    // Each kernel query may name a hard-linked text vnode by a different alias, so
    // bind the reported name to an executable mapping by inode, never by path text,
    // then compare that identity with a configured pin.
    let text = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(text_path)
    {
        Ok(text) => text,
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                || error.raw_os_error() == Some(libc::ELOOP) =>
        {
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    let text = text.metadata()?;
    let identity = (text.dev() as u32, text.ino());
    if !text.is_file() || !maps_executable(pid, identity)? {
        return Ok(false);
    }
    let images = match fs::canonicalize(images_dir).and_then(fs::read_dir) {
        Ok(images) => images,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    for image in images {
        let image = image?;
        let name = image.file_name();
        if !name.as_bytes().starts_with(comm) {
            continue;
        }
        let Some(digest) = name.to_str().and_then(pin_digest) else {
            continue;
        };
        let file = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(image.path())
        {
            Ok(file) => file,
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(libc::ELOOP) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        let metadata = file.metadata()?;
        if metadata.is_file()
            && (metadata.dev() as u32, metadata.ino()) == identity
            && digest_matches(file, digest)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

// Darwin SDK sys/proc_info.h, PROC_PIDREGIONPATHINFO. libc supplies the vnode
// type but not its region wrapper. The unused fields preserve the C layout.
#[cfg(target_os = "macos")]
#[repr(C)]
struct ProcessRegionWithPath {
    protection: u32,
    _region_flags: [u32; 3],
    _object_offset: u64,
    _region_counters: [u32; 14],
    address: u64,
    size: u64,
    vnode: libc::vnode_info_path,
}

#[cfg(target_os = "macos")]
fn maps_executable(pid: i32, identity: (u32, u64)) -> io::Result<bool> {
    const PROC_PIDREGIONPATHINFO: libc::c_int = 8;
    let mut address = 0;
    // Bound the scan if the process changes its mappings during verification.
    for _ in 0..4096 {
        // SAFETY: the C struct contains integer fields and arrays, for which zero is valid.
        let mut region: ProcessRegionWithPath = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of_val(&region) as libc::c_int;
        // SAFETY: region is writable and `size` is the full SDK struct size.
        let read = unsafe {
            libc::proc_pidinfo(
                pid,
                PROC_PIDREGIONPATHINFO,
                address,
                (&raw mut region).cast(),
                size,
            )
        };
        if read <= 0 {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(libc::EINVAL) {
                Ok(false)
            } else {
                Err(error)
            };
        }
        if read != size {
            return Err(io::Error::other("short process region info"));
        }
        let stat = region.vnode.vip_vi.vi_stat;
        if region.protection & libc::VM_PROT_EXECUTE as u32 != 0
            && (stat.vst_dev, stat.vst_ino) == identity
        {
            #[cfg(test)]
            eprintln!(
                "pid {pid} PROC_PIDREGIONPATHINFO path: {}",
                String::from_utf8_lossy(
                    &region
                        .vnode
                        .vip_path
                        .as_flattened()
                        .iter()
                        .take_while(|&&byte| byte != 0)
                        .map(|&byte| byte as u8)
                        .collect::<Vec<_>>()
                )
            );
            return Ok(true);
        }
        let Some(next) = region
            .address
            .checked_add(region.size)
            .filter(|&next| next > address)
        else {
            break;
        };
        address = next;
    }
    Ok(false)
}

fn digest_matches(mut file: fs::File, digest: &str) -> io::Result<bool> {
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 8192];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            return Ok(digest_hex(&hasher.finalize()) == digest);
        }
        hasher.update(&buffer[..read]);
    }
}

fn digest_hex(digest: &[u8]) -> String {
    digest
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// Process start time in clock ticks since boot, from `/proc/<pid>/stat` field 22.
#[cfg(not(target_os = "macos"))]
fn start_fingerprint(pid: i32) -> Result<Option<u64>, HostFailure> {
    let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        // `absent_or_failure` is Ok only for an absent process.
        Err(error) => return absent_or_failure(error).map(|_| None),
    };
    // `pid (comm) state ...`; comm may itself contain parentheses. Fields after
    // `)` start at field 3, so starttime (field 22) is the 20th token.
    let close = stat.rfind(')').ok_or(HostFailure::PidMismatch)?;
    let start = stat
        .get(close + 1..)
        .and_then(|rest| rest.split_whitespace().nth(19))
        .and_then(|field| field.parse::<u64>().ok())
        .ok_or(HostFailure::PidMismatch)?;
    Ok(Some(start))
}

/// Only ESRCH proves a pid is gone, plus a vanished /proc entry off macOS;
/// anything else is an I/O failure.
fn absent_or_failure(error: std::io::Error) -> Result<bool, HostFailure> {
    let vanished_proc_entry =
        cfg!(not(target_os = "macos")) && error.kind() == std::io::ErrorKind::NotFound;
    if vanished_proc_entry
        || rustix::io::Errno::from_io_error(&error) == Some(rustix::io::Errno::SRCH)
    {
        Ok(false)
    } else {
        Err(pre_io(error))
    }
}
