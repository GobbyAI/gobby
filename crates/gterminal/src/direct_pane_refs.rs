//! A local, read-only projection of committed workspace pane references.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use rustix::fs::{flock, FlockOperation};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const FILE: &str = "direct-pane-refs.json";
const LOCK: &str = "direct-pane-refs.lock";
const VERSION: u32 = 1;
const MAX_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Deserialize, Serialize)]
pub struct DirectPaneRefs {
    version: u32,
    pub host_epoch: String,
    local_node_ref: i32,
    panes: BTreeMap<String, Uuid>,
}

impl DirectPaneRefs {
    /// Keep the map valid for the duration of numeric pane I/O.
    pub fn read_lock(home: &Path) -> io::Result<File> {
        lock(home, FlockOperation::NonBlockingLockShared)
    }

    /// Exclude numeric pane I/O and other writers during publication or mutation.
    /// Call this from a blocking worker.
    pub fn try_write_lock(home: &Path) -> io::Result<File> {
        lock(home, FlockOperation::NonBlockingLockExclusive)
    }

    pub fn new(host_epoch: String, local_node_ref: i32, panes: BTreeMap<String, Uuid>) -> Self {
        Self {
            version: VERSION,
            host_epoch,
            local_node_ref,
            panes,
        }
    }

    pub fn load(home: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(home.join(FILE))?;
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.uid() != rustix::process::geteuid().as_raw()
            || metadata.mode() & 0o777 != 0o600
            || metadata.nlink() != 1
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unsafe pane map",
            ));
        }
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "pane map exceeds size limit",
            ));
        }
        let refs: Self = serde_json::from_slice(&bytes)?;
        if refs.version != VERSION || refs.host_epoch.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid pane map version or epoch",
            ));
        }
        Ok(refs)
    }

    pub fn publish(&self, home: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec(self)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "pane map exceeds size limit",
            ));
        }
        let mut temp = tempfile::NamedTempFile::new_in(home)?;
        temp.write_all(&bytes)?;
        temp.as_file().sync_all()?;
        temp.persist(home.join(FILE))?;
        File::open(home)?.sync_all()
    }

    pub fn invalidate(home: &Path) -> io::Result<()> {
        match std::fs::remove_file(home.join(FILE)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    pub fn resolve(&self, reference: &str) -> Result<Uuid, &'static str> {
        let parts: Vec<_> = reference.split(':').map(str::parse::<i32>).collect();
        let [Ok(node), Ok(workspace), Ok(tab), Ok(pane)] = parts.as_slice() else {
            return Err("direct pane reference must be node:workspace:tab:pane or a terminal UUID");
        };
        if *node != self.local_node_ref {
            return Err("direct pane I/O refuses a remote node reference");
        }
        self.panes
            .get(&format!("{node}:{workspace}:{tab}:{pane}"))
            .copied()
            .ok_or("pane reference has no live terminal in the local pane map")
    }
}

fn lock(home: &Path, operation: FlockOperation) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(home.join(LOCK))?;
    let metadata = file.metadata()?;
    let owner = rustix::process::geteuid().as_raw();
    if !metadata.is_file()
        || metadata.uid() != owner
        || metadata.mode() & 0o777 != 0o600
        || metadata.nlink() != 1
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unsafe pane map lock",
        ));
    }
    flock(&file, operation)?;
    Ok(file)
}
