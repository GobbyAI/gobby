-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '4c8c1099-0fa7-560d-9821-21b11af92243';
-- One active session whose terminal context names a synthetic parent pid.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity, terminal_context)
SELECT '6df30fed-7be5-585a-bf07-92a2beba6ff5', 'sessions_http_admission_post_sessions_find_by_terminal_context_managed_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', '11fadcf7-edf5-5890-b9ee-b70a757a0905', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '{"parent_pid": 424242, "tmux_pane": "%synthetic"}';
