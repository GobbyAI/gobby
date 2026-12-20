//! The compaction transcript reader for one delivery. The pipeline holds it before any session
//! row is prepared, so each scan reads the event's own row.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::pipeline::DispatchError;
use gobby_ingress::pipeline::compaction::{
    BoundaryQuery, BoundaryScan, CompactionReader, SessionTranscriptReader,
};
use gobby_sessions::hook_rows::HookRows;
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::transcript_service::TranscriptHost;
use gobby_sessions::transcripts::paths::TranscriptFolders;
use gobby_sessions::transcripts::raw_read::TranscriptRoots;
use gobby_workflows::event::HookEvent;
use tokio::sync::watch;
use uuid::Uuid;

pub(super) struct LaneReader {
    pub(super) pool: Arc<Pool>,
    pub(super) sink: StatusSink,
    pub(super) hub: Uuid,
    pub(super) user_home: PathBuf,
    pub(super) config: watch::Receiver<ConfigEpoch>,
    pub(super) transcripts: Arc<TranscriptHost>,
    /// The row whose transcript the last scan read.
    pub(super) scanned: Mutex<Option<Uuid>>,
}

impl LaneReader {
    fn remember(&self, row: Option<Uuid>) {
        *self.scanned.lock().unwrap_or_else(PoisonError::into_inner) = row;
    }
}

impl CompactionReader for LaneReader {
    fn scan<'a>(
        &'a self,
        event: &'a HookEvent,
        query: BoundaryQuery,
    ) -> BoxFut<'a, Result<Option<BoundaryScan>, DispatchError>> {
        Box::pin(async move {
            self.remember(None);
            let row = HookRows::new(&self.pool, &self.sink, None, self.hub)
                .find_by_external_id_any_project(
                    &event.session_id,
                    event.source.as_str(),
                    Some("terminal"),
                    self.hub,
                )
                .await
                .map_err(|_| DispatchError::SeamUnavailable)?;
            let Some(row) = row.filter(|row| row.machine_id == self.hub) else {
                return Ok(None);
            };
            let epoch = self.config.borrow().clone();
            let folders = TranscriptFolders::new(&self.user_home, Some(&epoch)).roots();
            let archive = self.transcripts.archive_root(Some(&epoch));
            let roots = TranscriptRoots {
                transcript_roots: &folders,
                archive_dir: &archive,
            };
            let scan = SessionTranscriptReader::new(&row, self.hub, &roots)
                .scan(event, query)
                .await?;
            self.remember(scan.is_some().then_some(row.id));
            Ok(scan)
        })
    }

    fn verified_parent_session(&self) -> Option<Uuid> {
        *self.scanned.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
