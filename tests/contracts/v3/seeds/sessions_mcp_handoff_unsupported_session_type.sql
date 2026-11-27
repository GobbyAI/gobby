-- The caller's session row is typed as something other than a terminal.
UPDATE sessions SET session_type = 'synthetic' WHERE external_id = 'sessions_mcp_handoff_unsupported_session_type/caller';
