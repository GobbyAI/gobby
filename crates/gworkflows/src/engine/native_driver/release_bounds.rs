//! The clean-ledger release's bounds, cut to the delivery deadline.

use std::time::Instant;

use crate::engine::eval_context::ReleaseBounds;

/// Each bound cut to the whole milliseconds left before `deadline`, and never 0 ms. None when
/// less than one millisecond is left: the release then answers a timeout with no transaction.
pub(super) fn clamp(
    bounds: ReleaseBounds,
    deadline: Instant,
    now: Instant,
) -> Option<ReleaseBounds> {
    let left =
        u64::try_from(deadline.saturating_duration_since(now).as_millis()).unwrap_or(u64::MAX);
    (left > 0).then(|| ReleaseBounds {
        lock_ms: bounds.lock_ms.clamp(1, left),
        statement_ms: bounds.statement_ms.clamp(1, left),
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    const BOUNDS: ReleaseBounds = ReleaseBounds {
        lock_ms: 1000,
        statement_ms: 5000,
    };

    fn left(millis: u64) -> Option<ReleaseBounds> {
        let now = Instant::now();
        clamp(BOUNDS, now + Duration::from_millis(millis), now)
    }

    #[test]
    fn bounds_under_the_time_left_are_kept() {
        assert_eq!(left(60_000), Some(BOUNDS));
    }

    #[test]
    fn bounds_over_the_time_left_are_cut_to_it() {
        let cut = |lock_ms, statement_ms| {
            Some(ReleaseBounds {
                lock_ms,
                statement_ms,
            })
        };
        assert_eq!(left(3000), cut(1000, 3000));
        assert_eq!(left(400), cut(400, 400));
        assert_eq!(left(1), cut(1, 1));
    }

    #[test]
    fn under_one_millisecond_left_answers_none() {
        let now = Instant::now();
        assert_eq!(clamp(BOUNDS, now + Duration::from_micros(999), now), None);
        assert_eq!(clamp(BOUNDS, now, now), None);
        assert_eq!(clamp(BOUNDS, now, now + Duration::from_secs(1)), None);
    }

    #[test]
    fn a_zero_bound_is_raised_to_one_millisecond() {
        let now = Instant::now();
        let zero = ReleaseBounds {
            lock_ms: 0,
            statement_ms: 0,
        };
        let raised = ReleaseBounds {
            lock_ms: 1,
            statement_ms: 1,
        };
        assert_eq!(clamp(zero, now + Duration::from_secs(5), now), Some(raised));
    }
}
