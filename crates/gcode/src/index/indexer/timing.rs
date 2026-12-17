use std::time::Instant;

/// Opt-in stderr diagnostics survive a killed index process's output capture.
pub(crate) struct IndexTimings {
    enabled: bool,
    phase: &'static str,
    started: Instant,
    phase_started: Instant,
    statements: Option<usize>,
}

impl IndexTimings {
    pub(crate) fn new(phase: &'static str) -> Self {
        let now = Instant::now();
        let timings = Self {
            enabled: std::env::var_os("GCODE_INDEX_TIMINGS").is_some_and(|value| value == "1"),
            phase,
            started: now,
            phase_started: now,
            statements: None,
        };
        timings.emit("start");
        timings
    }

    pub(crate) fn phase(&mut self, phase: &'static str) {
        self.emit("end");
        self.phase = phase;
        self.phase_started = Instant::now();
        self.statements = self.statements.map(|_| 0);
        self.emit("start");
    }

    /// Include the number of successfully completed SQL operations in this phase.
    pub(crate) fn counted(phase: &'static str) -> Self {
        let mut timings = Self::new(phase);
        timings.statements = timings.enabled.then_some(0);
        timings
    }

    pub(crate) fn statement_completed(&mut self) {
        if let Some(statements) = &mut self.statements {
            *statements += 1;
        }
    }

    pub(crate) fn sql<T, E>(
        phase: &'static str,
        operation: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        let mut timings = Self::counted(phase);
        let result = operation();
        if result.is_ok() {
            timings.statement_completed();
        }
        result
    }

    fn emit(&self, event: &str) {
        if self.enabled {
            let statements = self.statements.filter(|_| event == "end");
            let count = statements.map_or_else(String::new, |count| format!(" statements={count}"));
            eprintln!(
                "gcode_index_phase pid={} phase={} event={} elapsed_ms={} total_ms={}{}",
                std::process::id(),
                self.phase,
                event,
                self.phase_started.elapsed().as_millis(),
                self.started.elapsed().as_millis(),
                count,
            );
        }
    }
}

impl Drop for IndexTimings {
    fn drop(&mut self) {
        self.emit("end");
    }
}
