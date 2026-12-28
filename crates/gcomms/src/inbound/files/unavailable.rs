use std::path::Path;
use std::sync::Arc;

use uuid::Uuid;

use super::{AttachmentError, AttachmentRecord, StoredInboundAttachment};
use crate::adapter::{ChannelAdapter, InboundAttachment};
use crate::inbound::voice::VoiceSnapshot;
use crate::model::CommsMessage;

pub struct AttachmentRoot;

impl AttachmentRoot {
    pub fn open(_: &Path) -> Result<Self, AttachmentError> {
        Err(AttachmentError::Refused)
    }

    pub fn read_snapshot(
        &self,
        _: &AttachmentRecord,
        _: &CommsMessage,
        _: Uuid,
        _: u64,
    ) -> Result<Vec<u8>, AttachmentError> {
        Err(AttachmentError::Refused)
    }

    pub(in crate::inbound) async fn capture(
        self: &Arc<Self>,
        _: &dyn ChannelAdapter,
        _: &[InboundAttachment],
        _: u64,
        _: bool,
    ) -> Result<CapturedAttachments, AttachmentError> {
        Err(AttachmentError::Refused)
    }
}

pub(in crate::inbound) struct CapturedAttachments {
    pub files: Vec<StoredInboundAttachment>,
    pub voice: Option<VoiceSnapshot>,
}

impl CapturedAttachments {
    pub fn keep(self) {}
}

pub struct AdmittedFile;

impl AdmittedFile {
    pub fn open(_: &Path, _: &Path) -> Result<Self, AttachmentError> {
        Err(AttachmentError::Refused)
    }

    pub fn read(self, _: u64) -> Result<Vec<u8>, AttachmentError> {
        Err(AttachmentError::Refused)
    }

    pub fn read_named(self, _: &Path, _: u64) -> Result<Vec<u8>, AttachmentError> {
        Err(AttachmentError::Refused)
    }
}
