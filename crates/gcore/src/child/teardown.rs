//! The stages a Windows tree's stop takes from its ladder, apart from the platform calls that
//! carry them out, so the sequence is proved on every platform.

use std::time::Duration;

use super::run::StopLadder;

/// One stage of a Windows tree's stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stage {
    /// `CTRL_BREAK_EVENT` to the tree's own console group.
    Break,
    /// Wait this long for the tree to exit by itself.
    Wait(Duration),
    /// `TerminateJobObject` on the tree's job.
    Force,
    /// Wait this long for the forced tree to be gone.
    Settle(Duration),
}

/// The stop `ladder` gives a tree; `console` says whether the tree has a console group of its own
/// to break. A graceful ladder breaks that group, when there is one, and waits its grace; then
/// the job is forced and the force grace waited. An immediate force never breaks.
pub(super) fn stages(ladder: StopLadder, console: bool) -> Vec<Stage> {
    let mut stages = Vec::with_capacity(4);
    if let Some(grace) = ladder.term_grace {
        if console {
            stages.push(Stage::Break);
        }
        stages.push(Stage::Wait(grace));
    }
    stages.push(Stage::Force);
    stages.push(Stage::Settle(ladder.force_grace));
    stages
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{Stage, stages};
    use crate::child::StopLadder;

    const GRACE: Duration = Duration::from_secs(3);
    const SETTLE: Duration = Duration::from_secs(1);

    #[test]
    fn graceful_with_a_console_breaks_its_group_before_the_force() {
        let got = stages(StopLadder::graceful(GRACE, SETTLE), true);
        assert_eq!(
            got.first(),
            Some(&Stage::Break),
            "expected Break first for a graceful ladder with a console, got {got:?}"
        );
        assert_eq!(
            got,
            [
                Stage::Break,
                Stage::Wait(GRACE),
                Stage::Force,
                Stage::Settle(SETTLE)
            ],
            "expected Break, Wait(grace), Force, Settle(force grace)"
        );
    }

    #[test]
    fn graceful_without_a_console_waits_the_grace_then_forces() {
        assert_eq!(
            stages(StopLadder::graceful(GRACE, SETTLE), false),
            [Stage::Wait(GRACE), Stage::Force, Stage::Settle(SETTLE)],
            "expected Wait(grace), Force, Settle(force grace) and no Break without a console"
        );
    }

    #[test]
    fn immediate_force_never_breaks() {
        for console in [true, false] {
            assert_eq!(
                stages(StopLadder::immediate_force(SETTLE), console),
                [Stage::Force, Stage::Settle(SETTLE)],
                "expected Force, Settle(reap budget) and no Break or Wait (console {console})"
            );
        }
    }
}
