//! Wait for the staging match and gate the remaining child input.

use std::time::Instant;

use tokio::sync::oneshot;

use super::{LineTap, StageCause, StagedInput};

pub(super) struct StageWait {
    deadline: Instant,
    matched: oneshot::Receiver<()>,
    pub(super) release: oneshot::Sender<()>,
}

pub(super) async fn stage_event(wait: &mut Option<StageWait>) -> Result<(), StageCause> {
    let Some(wait) = wait else {
        return std::future::pending().await;
    };
    tokio::select! {
        biased;
        () = tokio::time::sleep_until(wait.deadline.into()) => Err(StageCause::BoundExpired),
        result = &mut wait.matched => result.map_err(|_| StageCause::StdoutEnded),
    }
}

pub(super) struct StageRest {
    pub(super) bytes: Vec<u8>,
    pub(super) release: oneshot::Receiver<()>,
}

pub(super) fn arm(
    stage: StagedInput,
    deadline: Instant,
) -> (Option<StageWait>, Option<LineTap>, Option<StageRest>) {
    let (notify, matched) = oneshot::channel();
    let (release, gate) = oneshot::channel();
    let deadline = Instant::now()
        .checked_add(stage.bound)
        .unwrap_or(deadline)
        .min(deadline);
    (
        Some(StageWait {
            deadline,
            matched,
            release,
        }),
        Some(LineTap::new(stage.matches, stage.line_limit, notify)),
        Some(StageRest {
            bytes: stage.rest,
            release: gate,
        }),
    )
}
