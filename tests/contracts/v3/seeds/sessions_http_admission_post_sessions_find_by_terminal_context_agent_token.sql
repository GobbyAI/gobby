-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'e77d2123-7e9c-5e43-a98c-5e5caf0e5f85';
-- One active session whose terminal context names a synthetic parent pid.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity, terminal_context)
SELECT '3b3e5df7-3953-586a-a660-225bbda1ad96', 'sessions_http_admission_post_sessions_find_by_terminal_context_agent_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', '43a62e54-81d0-5850-a120-9c759dd59cde', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '{"parent_pid": 424242, "tmux_pane": "%synthetic"}';
