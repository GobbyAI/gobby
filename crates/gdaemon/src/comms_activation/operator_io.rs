//! Daemon-internal operator I/O for the native communications owner.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_comms::attachments::tools::AttachmentTools;
use gobby_comms::model::ChannelConfig;
use gobby_comms::polling::SinkError;
use gobby_comms::store::StoreError;
use gobby_comms::telegram_adapter::{ChannelConfigWriter, TelegramAdapter};
use gobby_core::admission::Caller;
use gobby_core::route_family::BoxFut;
use gobby_voice::stt::SttEngine;
use uuid::Uuid;

/// Builds a Telegram adapter with the writer owned by this composition.
pub type TelegramAdapterBuilder =
    dyn Fn(Arc<dyn ChannelConfigWriter>) -> TelegramAdapter + Send + Sync;

/// Dependencies that must be available before the owner shares the inbound sink.
pub struct OperatorIoInputs {
    pub stt_engine: Option<Arc<dyn SttEngine>>,
    pub transcript_roots: Vec<PathBuf>,
    pub telegram_adapter: Option<Arc<TelegramAdapterBuilder>>,
}

/// Operations reached through the composed native owner.
pub trait OperatorIo: Send + Sync {
    fn start_channel<'a>(&'a self, channel: &'a ChannelConfig)
    -> BoxFut<'a, Result<(), SinkError>>;

    fn session_status_changed(&self, session_id: Uuid) -> BoxFut<'_, Result<(), SinkError>>;

    fn attachment_tools(&self) -> &AttachmentTools;

    fn open_mirror<'a>(
        &'a self,
        caller: &'a Caller,
        session_id: Uuid,
        transcript_path: &'a Path,
    ) -> BoxFut<'a, Result<Option<(File, u64)>, StoreError>>;

    fn channel_config_writer(&self) -> Arc<dyn ChannelConfigWriter>;
}
