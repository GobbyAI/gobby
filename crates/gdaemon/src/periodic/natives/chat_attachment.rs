//! The sweep that removes stale chat uploads no message holds.

use std::io;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use gobby_chat::sweep::StaleUploads;
use gobby_core::family::{ConfigEpoch, FamilyContext};

use super::{AttemptContext, NativeContext, NativeFuture, NativeOutcome, NativeStep, NativeStop};

pub(super) const GROUP: &str = "chat-attachment-cleanup";
pub(super) const SWEEP: &str = "chat-attachment-sweep";

/// The cut the loop list gives the sweep step.
pub(super) const CUT: &str = "CP-WAVE3-CUT";

/// Accepts only [`CUT`]. It adds no second switch: the chat family's Native
/// backend activates the cut.
pub(super) fn cut_active(id: &str, _context: &NativeContext<'_>) -> bool {
    id == CUT
}

/// The configured interval of each attempt's epoch, for the captured-cadence metadata; a
/// failed pass waits the same interval.
pub(super) fn cadence(epoch: &ConfigEpoch) -> (Duration, Option<Duration>) {
    (gobby_chat::sweep::interval(epoch), None)
}

pub(super) fn sweep(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    let family = context
        .family
        .ok_or_else(|| io::Error::other("the family context is unavailable"))?;
    let share = crate::native_pools::lease_pool_share(family.budget());
    let pool = crate::native_pools::build_set(context.database_url, false, context.fence, share)
        .map_err(io::Error::other)?
        .active;
    if context.fence.is_none() {
        pool.revoke_fence();
    }
    Ok(Arc::new(ChatAttachmentSweep {
        sweep: Arc::new(StaleUploads::new(Arc::new(pool), family)),
        family: family.clone(),
        clock: context.clock.unwrap_or(SystemTime::now),
    }))
}

struct ChatAttachmentSweep {
    sweep: Arc<StaleUploads>,
    family: FamilyContext,
    clock: fn() -> SystemTime,
}

impl NativeStep for ChatAttachmentSweep {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        self.run_attempt(stop, None)
    }

    /// Retention, the age anchor and the next delay come from the attempt's capture; without
    /// one, from the family's epoch and the lease's clock at the pass's entry. The pass
    /// reports that epoch's interval after success and failure alike, so the configured delay
    /// holds whether or not the lease captures attempts.
    fn run_attempt(&self, stop: NativeStop, context: Option<&AttemptContext>) -> NativeFuture {
        let (epoch, anchor) = context.map_or_else(
            || (self.family.config_epoch(), (self.clock)()),
            |context| (context.epoch.clone(), context.utc_anchor),
        );
        let sweep = Arc::clone(&self.sweep);
        Box::pin(async move {
            let next_delay = Some(gobby_chat::sweep::interval(&epoch));
            let cutoff = gobby_chat::sweep::cutoff(&epoch, anchor);
            match sweep.sweep(cutoff, &stop).await {
                Ok(removed) => {
                    if removed > 0 {
                        tracing::info!(removed, "removed stale unbound chat attachments");
                    }
                    NativeOutcome {
                        ok: true,
                        error: None,
                        next_delay,
                        count: None,
                    }
                }
                Err(error) => NativeOutcome {
                    ok: false,
                    error: Some(error.to_string()),
                    next_delay,
                    count: None,
                },
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use gobby_core::family::ConfigEpoch;
    use serde_json::json;

    use crate::periodic::natives::{NATIVE_STEPS, NativeEntry};
    use crate::periodic::registry::{GroupOrigin, SegmentSpec};
    use crate::periodic::steps::groups;

    const GROUP: &str = "chat-attachment-cleanup";
    const STEP: &str = "chat-attachment-sweep";

    fn registrations() -> impl Iterator<Item = &'static NativeEntry> {
        NATIVE_STEPS.iter().filter(|entry| entry.step == STEP)
    }

    #[test]
    fn registers_the_chat_sweep_once_for_its_cut() {
        let entries: Vec<_> = registrations()
            .map(|entry| {
                let cut = entry.cut.as_ref().map(|cut| cut.id);
                (entry.group, entry.family, cut)
            })
            .collect();

        assert_eq!(entries, [(GROUP, Some("chat"), Some("CP-WAVE3-CUT"))]);
    }

    #[test]
    fn reads_the_sweep_delay_from_each_captured_config_epoch() {
        let cadence = registrations().find_map(|entry| entry.cadence);
        let epoch = |revision, minutes| ConfigEpoch {
            revision,
            active_values: Arc::new(serde_json::Map::from_iter([(
                "chat.attachment_gc_interval_minutes".into(),
                json!(minutes),
            )])),
        };
        let first = epoch(1, 7);
        let later = epoch(2, 19);

        assert_eq!(
            cadence.map(|delay| (delay(&first), delay(&later), delay(&first))),
            Some((
                (Duration::from_secs(7 * 60), None),
                (Duration::from_secs(19 * 60), None),
                (Duration::from_secs(7 * 60), None),
            ))
        );
        assert_eq!(
            cadence.map(|delay| delay(&ConfigEpoch::unpublished())),
            Some((Duration::from_secs(60 * 60), None))
        );
    }

    #[test]
    fn overlays_the_single_hub_worker_step() {
        let rows: Vec<_> = groups()
            .into_iter()
            .filter(|row| row.group == GROUP)
            .collect();
        let [row] = rows.as_slice() else {
            panic!("expected one worker row, got {}", rows.len());
        };
        assert_eq!(row.origin, GroupOrigin::WorkerRow);
        assert!(row.hub_only);
        assert_eq!(row.cadence.first_run, Duration::ZERO);
        assert_eq!(
            row.segments,
            [SegmentSpec::Python {
                steps: vec![STEP.to_owned()],
            }]
        );

        let overlays: Vec<_> = registrations()
            .map(|entry| (entry.hub_only, entry.spec.is_none()))
            .collect();
        assert_eq!(overlays, [(true, true)]);
    }
}
