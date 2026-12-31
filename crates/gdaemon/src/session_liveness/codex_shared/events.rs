use super::{CodexConnectionGeneration, CodexThreadState};

#[derive(Clone, Copy)]
struct ReadStamp;

// Tests-first surface. Production event tracking is added after the witness.
struct ThreadEvents;

impl ThreadEvents {
    fn new(_generation: CodexConnectionGeneration) -> Self {
        Self
    }

    fn watch(&mut self, _thread: &str) {}

    fn notify_closed(&mut self, _thread: &str) {}

    fn notify_status(&mut self, _thread: &str, _not_loaded: bool) {}

    fn before_read(&self, _thread: &str) -> ReadStamp {
        ReadStamp
    }

    fn confirms_release(&self, _stamp: ReadStamp, _state: &CodexThreadState) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    const THREAD: &str = "first-thread";
    const SIBLING: &str = "second-thread";

    fn events(generation: u128) -> ThreadEvents {
        let mut events = ThreadEvents::new(CodexConnectionGeneration(Uuid::from_u128(generation)));
        events.watch(THREAD);
        events.watch(SIBLING);
        events
    }

    #[test]
    fn release_requires_exact_close_then_fresh_not_loaded_read() {
        let mut events = events(1);
        let initial = events.before_read(THREAD);
        assert!(!events.confirms_release(initial, &CodexThreadState::NotLoaded));

        events.notify_closed(SIBLING);
        let sibling_closed = events.before_read(THREAD);
        assert!(!events.confirms_release(sibling_closed, &CodexThreadState::NotLoaded));

        events.notify_closed(THREAD);
        assert!(!events.confirms_release(sibling_closed, &CodexThreadState::NotLoaded));
        let closed = events.before_read(THREAD);
        assert!(!events.confirms_release(closed, &CodexThreadState::Idle));
        assert!(
            events.confirms_release(closed, &CodexThreadState::NotLoaded),
            "a current close and matching fresh read prove release"
        );

        events.notify_status(THREAD, false);
        assert!(!events.confirms_release(closed, &CodexThreadState::NotLoaded));
        let reloaded = events.before_read(THREAD);
        assert!(!events.confirms_release(reloaded, &CodexThreadState::NotLoaded));
    }

    #[test]
    fn release_evidence_cannot_cross_connection_generations() {
        let mut previous = events(1);
        previous.notify_status(THREAD, true);
        let read = previous.before_read(THREAD);
        assert!(
            previous.confirms_release(read, &CodexThreadState::NotLoaded),
            "a current not-loaded event and matching read prove release"
        );

        let mut replacement = events(2);
        replacement.notify_status(THREAD, true);
        assert!(!replacement.confirms_release(read, &CodexThreadState::NotLoaded));
    }
}
