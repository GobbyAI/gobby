-- One active session whose terminal context names a synthetic parent pid.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity, terminal_context)
SELECT 'b269ba3d-a8c0-585b-b0af-a0731377864f', 'sessions_http_find_by_terminal_context/subject', '21000000-0000-4000-8000-000000000002', 'claude', '654c4de6-cf46-501e-97a5-27c85227caca', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '{"parent_pid": 424242, "tmux_pane": "%synthetic"}';
