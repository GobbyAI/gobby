//! Python v1 composer snapshot. Reversible edits have process-local provenance.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufReader, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{ComposerLedger, Entry, Subscription};

const VERSION: u32 = 1;

#[derive(Deserialize, PartialEq, Serialize)]
pub(super) struct Snapshot {
    version: u32,
    seq: u64,
    host: Option<(String, u64)>,
    terminals: BTreeMap<String, Entry>,
}

impl Snapshot {
    pub(super) fn capture(ledger: &ComposerLedger) -> Self {
        let state = Self {
            version: VERSION,
            seq: ledger.seq,
            host: ledger.host.clone(),
            terminals: ledger.terminals.clone(),
        };
        #[cfg(unix)]
        let state = state.with_guards(ledger);
        state
    }

    #[cfg(unix)]
    fn with_guards(mut self, ledger: &ComposerLedger) -> Self {
        let mut guard_seq = None;
        ledger.guards.for_each_target(|terminal| {
            let seq = *guard_seq.get_or_insert_with(|| super::next(&mut self.seq));
            self.terminals
                .entry(terminal.to_owned())
                .or_default()
                .block(super::BlockReason::Gap, seq);
        });
        self
    }
}

pub(super) fn load(path: &Path) -> io::Result<ComposerLedger> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(ComposerLedger::default());
        }
        Err(error) => return Err(error),
    };
    let snapshot: Snapshot = serde_json::from_reader(BufReader::new(file))?;
    if snapshot.version != VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported composer snapshot version",
        ));
    }
    let max_seq = snapshot
        .terminals
        .values()
        .flat_map(|entry| {
            [
                entry.clean_seq,
                entry.human_seq,
                entry.typed_seq,
                entry.unsafe_seq,
                entry.flagged_seq,
                entry.unflagged_seq,
                entry.pending_seq,
                entry.dialog_seq,
                entry.interrupt_prior_human_seq.unwrap_or_default(),
            ]
        })
        .max()
        .unwrap_or_default();
    if snapshot.seq < max_seq
        || snapshot.seq == u64::MAX
        || snapshot
            .host
            .as_ref()
            .is_some_and(|(epoch, _)| epoch.is_empty())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid composer snapshot cursor",
        ));
    }
    Ok(ComposerLedger {
        seq: snapshot.seq,
        host: snapshot.host,
        terminals: snapshot.terminals,
        subscription: Subscription::Awaiting,
        ..ComposerLedger::default()
    })
}

pub(super) fn save(ledger: &ComposerLedger, path: &Path) -> io::Result<()> {
    write_snapshot(&Snapshot::capture(ledger), path)
}

pub(super) fn write_snapshot(snapshot: &Snapshot, path: &Path) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(&mut temp, snapshot)?;
    temp.flush()?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|error| error.error)?;
    fs::File::open(parent)?.sync_all()
}
