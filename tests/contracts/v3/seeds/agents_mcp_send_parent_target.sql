-- The spawned caller's session names the parent principal as its parent.
UPDATE sessions SET parent_session_id = (SELECT id FROM sessions WHERE external_id = 'agents_mcp_send_parent_target/parent') WHERE external_id = 'agents_mcp_send_parent_target/caller';
