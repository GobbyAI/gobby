-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '1d17fbd9-202a-5304-8e19-cd6a2497cfc8';
-- One active session whose terminal context names a synthetic parent pid.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity, terminal_context)
SELECT '164bc1b2-4d02-51f0-9f53-1e42f10d94ff', 'sessions_http_admission_post_sessions_find_by_terminal_context_own_session_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', '5f58f8f7-cfa6-5495-98c2-16577b5b442b', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '{"parent_pid": 424242, "tmux_pane": "%synthetic"}';
