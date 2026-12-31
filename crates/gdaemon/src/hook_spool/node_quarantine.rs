//! Node-only spool quarantine through the same directory proof as retention.

use super::{DRAIN_CLAIMS, SpoolIdentity};
use anyhow::{Context, Result};
use gobby_ingress::inbox::retention::{NodeHookInbox, QuarantineDirectory};
use rustix::fs::{AtFlags, Mode, OFlags, linkat, openat, renameat, unlinkat};
use rustix::io::Errno;
use serde_json::json;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

pub(crate) async fn write(
    path: &Path,
    reason: &'static str,
    identity: &SpoolIdentity,
    boundary: fn(&Path, &'static str),
) -> Result<bool> {
    let path = path.to_owned();
    let identity = identity.clone();
    tokio::task::spawn_blocking(move || {
        let parent = path.parent().context("spool has no parent")?;
        let name = path.file_name().context("spool has no filename")?;
        let inbox = NodeHookInbox::open(parent)?;
        let quarantine = QuarantineDirectory::create(&inbox)?;
        let Some(claim) = NodeClaim::take(&inbox, name, &identity)? else {
            return Ok(false);
        };
        let payload = format!(
            "{}-{}.json",
            path.file_stem().unwrap_or_default().to_string_lossy(),
            uuid::Uuid::new_v4(),
        );
        let meta = format!("{payload}.meta.json");
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut sidecar = File::from(openat(&quarantine, meta, flags, Mode::RUSR | Mode::WUSR)?);
        sidecar.write_all(&serde_json::to_vec(&json!({
            "reason": reason,
            "quarantined_at": chrono::Utc::now().to_rfc3339(),
        }))?)?;
        sidecar.sync_all()?;
        boundary(&path, "quarantine");
        renameat(
            &claim.directory,
            claim.private.as_str(),
            &quarantine,
            payload,
        )?;
        quarantine.sync_all()?;
        claim.directory.sync_all()?;
        Ok(true)
    })
    .await?
}

struct NodeClaim<'a> {
    inbox: &'a NodeHookInbox,
    original: &'a OsStr,
    directory: File,
    private: String,
}

impl<'a> NodeClaim<'a> {
    fn take(
        inbox: &'a NodeHookInbox,
        original: &'a OsStr,
        identity: &SpoolIdentity,
    ) -> io::Result<Option<Self>> {
        let directory = inbox.create_child(DRAIN_CLAIMS)?;
        let private = format!("{}.{}", uuid::Uuid::new_v4(), original.to_string_lossy());
        match renameat(inbox, original, &directory, private.as_str()) {
            Ok(()) => (),
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        let claim = Self {
            inbox,
            original,
            directory,
            private,
        };
        claim.directory.sync_all()?;
        inbox.sync_all()?;
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let file = File::from(openat(
            &claim.directory,
            claim.private.as_str(),
            flags,
            Mode::empty(),
        )?);
        let (captured, expected) = (file.metadata()?, identity.file.metadata()?);
        let matches = captured.is_file()
            && captured.dev() == expected.dev()
            && captured.ino() == expected.ino();
        Ok(matches.then_some(claim))
    }

    fn restore(&self) -> io::Result<()> {
        // A newer producer wins. The existing drain recovery retains a colliding private claim.
        match linkat(
            &self.directory,
            self.private.as_str(),
            self.inbox,
            self.original,
            AtFlags::empty(),
        ) {
            Ok(()) => (),
            Err(Errno::EXIST | Errno::NOENT) => return Ok(()),
            Err(error) => return Err(error.into()),
        }
        self.inbox.sync_all()?;
        unlinkat(&self.directory, self.private.as_str(), AtFlags::empty())?;
        self.directory.sync_all()
    }
}

impl Drop for NodeClaim<'_> {
    fn drop(&mut self) {
        if let Err(error) = self.restore() {
            tracing::warn!(target: "gobby.hooks", %error, "Node hook drain retained a private claim");
        }
    }
}
