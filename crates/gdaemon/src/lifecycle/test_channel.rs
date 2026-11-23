//! A scripted worker channel shared by the lifecycle tests.

use std::collections::VecDeque;

use crate::lifecycle::worker_handshake::{ChannelError, WorkerChannel};

/// A scripted peer. Each exchange pops the next reply, and every request is recorded.
#[derive(Default)]
pub(crate) struct ScriptedChannel {
    pub(crate) replies: VecDeque<Result<Vec<u8>, ChannelError>>,
    pub(crate) requests: Vec<Vec<u8>>,
}

impl ScriptedChannel {
    pub(crate) fn replying(
        replies: impl IntoIterator<Item = Result<Vec<u8>, ChannelError>>,
    ) -> Self {
        Self {
            replies: replies.into_iter().collect(),
            requests: Vec::new(),
        }
    }
}

impl WorkerChannel for ScriptedChannel {
    async fn exchange(
        &mut self,
        request: &[u8],
        _reply_limit: usize,
    ) -> Result<Vec<u8>, ChannelError> {
        self.requests.push(request.to_vec());
        self.replies
            .pop_front()
            .unwrap_or_else(|| panic!("exchange with no scripted reply"))
    }
}
