//! The claims of an agent run's sessions (#26002). They are released only once the agent is
//! proven gone, so the stale-claim sweep leaves them alone. This module holds the one definition
//! of "a session of a run" that the sweep's guard and run recovery share.

/// The runs a session belongs to: every run that names it as its child session, and the run its
/// own `sessions.agent_run_id` names, whatever their status. `session` is an SQL expression for
/// the session id. Yields `id`, `status` and `created_at` of `agent_runs`.
pub fn runs_of_session(session: &str) -> String {
    format!(
        "SELECT r.id, r.status, r.created_at FROM agent_runs r
         WHERE r.child_session_id = {session}
            OR r.id = (SELECT s.agent_run_id FROM sessions s WHERE s.id = {session})"
    )
}
