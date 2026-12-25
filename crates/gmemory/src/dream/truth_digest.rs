//! The current platform facts the dream planner judges memories against.

/// Render the platform truth digest for a hub daemon listening on `bind_host:daemon_port`.
pub fn current_truth_digest(daemon_port: u16, bind_host: &str) -> String {
    let _ = (daemon_port, bind_host);
    String::new()
}
