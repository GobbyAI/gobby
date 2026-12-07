//! The Rust-mode stop: its budget and, from later commits, the stop driver.

pub mod budget;
pub mod control;

/// Logs one stop phase at its end.
pub(crate) fn phase(name: &str) {
    tracing::info!(target: "gobby.daemon", "stop phase {name}");
}
