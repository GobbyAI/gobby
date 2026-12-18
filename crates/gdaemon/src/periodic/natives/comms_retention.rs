//! Lease-owned replacement for the two COMMS-1 steps of the `comms-message-cleanup` worker
//! row (`src/gobby/worker/periodic/messaging.py`, `_comms_group`).

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::periodic::natives::{CohortPolicy, NATIVE_STEPS, NativeContext, NativeEntry};

    const GROUP: &str = "comms-message-cleanup";
    const KEYS: &[(&str, &str)] = &[
        (GROUP, "comms-messages"),
        (GROUP, "comms-message-attachment-files"),
    ];

    fn registrations() -> Vec<&'static NativeEntry> {
        NATIVE_STEPS
            .iter()
            .filter(|entry| entry.group == GROUP)
            .collect()
    }

    /// Both COMMS-1 steps bind together on a hub, for the communications family, at the cut
    /// the loop list names; the row's AG-3 and COMMS-2 steps stay with the worker.
    #[test]
    fn registers_the_comms_cohort_once_for_its_cut() {
        let entries: Vec<_> = registrations()
            .into_iter()
            .map(|entry| {
                (
                    entry.step,
                    entry.family,
                    entry.hub_only,
                    entry.cohort,
                    entry.cut.as_ref().map(|cut| cut.id),
                )
            })
            .collect();

        let expected: Vec<_> = KEYS
            .iter()
            .map(|(_, step)| {
                (
                    *step,
                    Some("communications"),
                    true,
                    Some(CohortPolicy::Members(KEYS)),
                    Some("CP-WAVE3-CUT"),
                )
            })
            .collect();
        assert_eq!(entries, expected);
    }

    /// The cut predicate accepts only its own cut.
    #[test]
    fn its_cut_accepts_only_wave_three() {
        let entries = registrations();
        assert!(!entries.is_empty(), "the cohort is registered");
        let context = NativeContext {
            database_url: "",
            home: Path::new("/nonexistent"),
            fence: None,
            family: None,
            clock: None,
        };
        for entry in entries {
            let cut = entry.cut.as_ref().map(|cut| cut.active);
            assert!(cut.is_some_and(|active| active("CP-WAVE3-CUT", &context)));
            assert!(cut.is_some_and(|active| !active("CP-WAVE5-CUT", &context)));
        }
    }
}
