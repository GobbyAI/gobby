use std::io;
#[cfg(unix)]
use std::io::Read;
use std::num::NonZeroUsize;

use gobby_core::domain_error::DomainError;
#[cfg(unix)]
use gobby_core::files_home::{Cancel, Durability};
use gobby_core::files_home::{DirectoryScan, FilesHomeError, Identity, RelPath, Unlinked};
use uuid::Uuid;

use super::OutputFiles;

#[cfg(all(test, unix))]
#[path = "recovery/tests.rs"]
mod tests;

const ORPHAN_PAGE_LIMIT: NonZeroUsize = NonZeroUsize::new(500).expect("positive page limit");
#[cfg(unix)]
const RECEIPT_BYTES: u64 = 32;

pub(crate) struct OutputReceipt {
    run_id: Uuid,
    raw: Identity,
    receipt: Identity,
}

pub(crate) enum InterruptedCapture {
    Published,
    Staged(Identity),
    Unproven,
}

impl OutputFiles {
    #[cfg(unix)]
    pub(super) fn write_receipt(&self, run_id: Uuid, raw: Identity) -> Result<(), FilesHomeError> {
        let dev = raw.dev.to_be_bytes();
        let ino = raw.ino.to_be_bytes();
        let mut bytes = run_id
            .as_bytes()
            .as_slice()
            .chain(dev.as_slice())
            .chain(ino.as_slice());
        let published = self.0.write_stream(
            &receipt_path(run_id)?,
            &mut bytes,
            RECEIPT_BYTES,
            &Cancel::new(),
        )?;
        if published.durability != Durability::Complete {
            return Err(io::Error::other("cron output receipt could not be made durable").into());
        }
        Ok(())
    }

    pub(crate) fn open_stored(
        &self,
        run: Uuid,
        reference: &str,
        bytes_seen: u64,
    ) -> Result<gobby_core::files_home::Admitted<std::fs::File>, FilesHomeError> {
        let receipt = self.read_receipt(run)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "cron output receipt missing")
        })?;
        self.open_published(run, reference, receipt.raw, bytes_seen)
    }

    #[cfg(unix)]
    fn read_receipt(&self, run_id: Uuid) -> Result<Option<OutputReceipt>, FilesHomeError> {
        let file = match self.0.open_read(&receipt_path(run_id)?) {
            Ok(file) => file,
            Err(FilesHomeError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let invalid_receipt =
            || io::Error::new(io::ErrorKind::InvalidData, "invalid cron output receipt");
        if file.len() != RECEIPT_BYTES {
            return Err(invalid_receipt().into());
        }
        let mut reader = file.get();
        let mut recorded_id = [0; 16];
        reader.read_exact(&mut recorded_id)?;
        if &recorded_id != run_id.as_bytes() {
            return Err(invalid_receipt().into());
        }
        let mut dev = [0; 8];
        let mut ino = [0; 8];
        reader.read_exact(&mut dev)?;
        reader.read_exact(&mut ino)?;
        Ok(Some(OutputReceipt {
            run_id,
            raw: Identity {
                dev: u64::from_be_bytes(dev),
                ino: u64::from_be_bytes(ino),
            },
            receipt: file.identity(),
        }))
    }

    #[cfg(not(unix))]
    fn read_receipt(&self, _run_id: Uuid) -> Result<Option<OutputReceipt>, FilesHomeError> {
        Err(FilesHomeError::Unsupported)
    }

    fn remove_receipt(&self, receipt: OutputReceipt) -> Result<(), FilesHomeError> {
        let removed = match self.published_identity(receipt.run_id)? {
            Some(identity) if identity == receipt.raw => {
                self.unlink_if(receipt.run_id, receipt.raw)?
            }
            Some(_) => Unlinked::Changed,
            None => Unlinked::Missing,
        };
        let can_remove_receipt = if removed == Unlinked::Removed {
            true
        } else if let Some(staged) = self.staged_path(receipt.run_id, receipt.raw)? {
            matches!(
                self.0.unlink_if(&staged, receipt.raw)?,
                Unlinked::Removed | Unlinked::Missing
            )
        } else {
            removed == Unlinked::Missing
        };
        if can_remove_receipt {
            self.0
                .unlink_if(&receipt_path(receipt.run_id)?, receipt.receipt)?;
        }
        Ok(())
    }

    pub(crate) fn interrupted_capture(
        &self,
        run_id: Uuid,
    ) -> Result<InterruptedCapture, FilesHomeError> {
        let Some(receipt) = self.read_receipt(run_id)? else {
            return Ok(InterruptedCapture::Unproven);
        };
        if self.published_identity(run_id)? == Some(receipt.raw) {
            Ok(InterruptedCapture::Published)
        } else if self.staged_path(run_id, receipt.raw)?.is_some() {
            Ok(InterruptedCapture::Staged(receipt.raw))
        } else {
            Ok(InterruptedCapture::Unproven)
        }
    }

    fn published_identity(&self, run_id: Uuid) -> Result<Option<Identity>, FilesHomeError> {
        match self.0.open_read(&super::output_path(run_id)?) {
            Ok(file) => Ok(Some(file.identity())),
            Err(FilesHomeError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn staged_path(
        &self,
        run_id: Uuid,
        expected: Identity,
    ) -> Result<Option<RelPath>, FilesHomeError> {
        let directory = RelPath::new(&format!("cron/{run_id}"))?;
        let mut scan = match self.0.scan_directory(&directory) {
            Ok(scan) => scan,
            Err(FilesHomeError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        loop {
            let page = self.0.next_directory_page(&mut scan, ORPHAN_PAGE_LIMIT)?;
            for name in page.names {
                let Some(name) = name.to_str().filter(|name| is_raw_stage_name(name)) else {
                    continue;
                };
                let path = RelPath::new(&format!("{}/{name}", directory.as_str()))?;
                match self.0.open_read(&path) {
                    Ok(file) if file.identity() == expected => return Ok(Some(path)),
                    Ok(_) => {}
                    Err(FilesHomeError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
            if page.complete {
                return Ok(None);
            }
        }
    }

    pub(crate) fn orphan_candidates(
        &self,
        cursor: &mut Option<DirectoryScan>,
    ) -> Result<Vec<Uuid>, FilesHomeError> {
        Self::require_receipt_support()?;
        let mut scan = match cursor.take() {
            Some(scan) => scan,
            None => match self.0.scan_directory(&RelPath::new("cron")?) {
                Ok(scan) => scan,
                Err(FilesHomeError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(Vec::new());
                }
                Err(error) => return Err(error),
            },
        };
        let page = self.0.next_directory_page(&mut scan, ORPHAN_PAGE_LIMIT)?;
        *cursor = (!page.complete).then_some(scan);
        Ok(page
            .names
            .into_iter()
            .filter_map(|name| {
                let text = name.to_str()?;
                let run_id = Uuid::parse_str(text).ok()?;
                (run_id.to_string() == text).then_some(run_id)
            })
            .collect())
    }
}

// FilesHome gives each staged stream a private sibling named .<leaf>.<uuid-simple>.tmp.
fn is_raw_stage_name(name: &str) -> bool {
    let Some(id) = name
        .strip_prefix(".output.raw.")
        .and_then(|name| name.strip_suffix(".tmp"))
    else {
        return false;
    };
    Uuid::parse_str(id).is_ok_and(|uuid| uuid.simple().to_string() == id)
}

fn receipt_path(run_id: Uuid) -> Result<RelPath, FilesHomeError> {
    RelPath::new(&format!("cron/{run_id}/output.identity"))
}

pub(crate) async fn collect_receipts(
    files: &OutputFiles,
    ids: Vec<Uuid>,
) -> Result<Vec<OutputReceipt>, DomainError> {
    let files = files.clone();
    tokio::task::spawn_blocking(move || {
        ids.into_iter().filter_map(|run_id| {
        match files.read_receipt(run_id) {
            Ok(receipt) => receipt,
            Err(error) => {
                tracing::warn!(%run_id, %error, "could not read cron output publication receipt");
                None
            }
        }
    }).collect()
    })
    .await
    .map_err(DomainError::internal)
}

pub(crate) async fn remove_receipts(files: &OutputFiles, receipts: Vec<OutputReceipt>) {
    if receipts.is_empty() {
        return;
    }
    let files = files.clone();
    let removed = tokio::task::spawn_blocking(move || {
        for receipt in receipts {
            let run_id = receipt.run_id;
            if let Err(error) = files.remove_receipt(receipt) {
                tracing::warn!(%run_id, %error, "could not remove committed cron output; retry via orphan cleanup");
            }
        }
    }).await;
    if let Err(error) = removed {
        tracing::warn!(%error, "cron output cleanup worker failed; retry via orphan cleanup");
    }
}
