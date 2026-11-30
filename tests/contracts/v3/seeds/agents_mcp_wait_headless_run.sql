-- The caller's agent run is on a provider whose spawned CLI is headless.
UPDATE agent_runs SET provider = 'droid' WHERE child_session_id = (SELECT id FROM sessions WHERE external_id = 'agents_mcp_wait_headless_run/caller');
