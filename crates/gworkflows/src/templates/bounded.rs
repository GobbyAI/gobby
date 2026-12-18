//! Containment of the authored-input validation render (#26879).
//!
//! RED stub: [`check_then`] delegates without checking the budget, which is today's
//! behaviour of the built-ins it will guard (they are charged only after they allocate).

use minijinja::{Error, State};

/// Runs `delegate`, which will allocate about `bytes`, only when the render's remaining
/// budget can pay for them; a render without a budget (a runtime render) always delegates.
#[cfg_attr(not(test), expect(dead_code, reason = "wired in by GREEN 4914"))]
pub(super) fn check_then<T>(
    state: &State,
    bytes: usize,
    delegate: impl FnOnce() -> Result<T, Error>,
) -> Result<T, Error> {
    let _ = (state, bytes);
    delegate()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use minijinja::{Environment, ErrorKind, State, Value};

    use super::check_then;

    /// The budget of the probe renders, in fuel units.
    const PROBE_FUEL: u64 = 1_000;

    /// A request far beyond what `PROBE_FUEL` units of 64 bytes can pay for.
    const OVER_BUDGET: usize = 1024 * 1024;

    /// A request well inside the probe budget.
    const UNDER_BUDGET: usize = 64;

    /// Renders `{{ 0 | probe }}`, where the probe asks `check_then` for `bytes`, and
    /// reports whether the delegate ran alongside the render's outcome.
    fn probe(fuel: Option<u64>, bytes: usize) -> (bool, Result<String, ErrorKind>) {
        let ran = Arc::new(AtomicBool::new(false));
        let spy = Arc::clone(&ran);
        let mut env = Environment::new();
        env.set_fuel(fuel);
        env.add_filter("probe", move |state: &State, _value: Value| {
            check_then(state, bytes, || {
                spy.store(true, Ordering::SeqCst);
                Ok(Value::from("ran"))
            })
        });
        let outcome = env
            .render_str("{{ 0 | probe }}", ())
            .map_err(|error| error.kind());
        (ran.load(Ordering::SeqCst), outcome)
    }

    #[test]
    fn an_over_budget_request_is_refused_before_the_delegate_runs() {
        let (ran, outcome) = probe(Some(PROBE_FUEL), OVER_BUDGET);
        assert!(!ran, "the delegate ran before the budget was checked");
        assert_eq!(outcome, Err(ErrorKind::OutOfFuel));
    }

    #[test]
    fn a_request_the_budget_covers_runs_the_delegate_once() {
        let (ran, outcome) = probe(Some(PROBE_FUEL), UNDER_BUDGET);
        assert!(ran);
        assert_eq!(outcome, Ok("ran".to_owned()));
    }

    #[test]
    fn a_render_without_a_budget_always_delegates() {
        let (ran, outcome) = probe(None, OVER_BUDGET);
        assert!(ran);
        assert_eq!(outcome, Ok("ran".to_owned()));
    }
}
