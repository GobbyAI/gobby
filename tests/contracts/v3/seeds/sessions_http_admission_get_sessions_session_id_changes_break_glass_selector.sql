-- A session over a checkout with one modified file.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'c3b6eea7-7808-5dce-9466-410698b0aba5', 'sessions_http_admission_get_sessions_session_id_changes_break_glass_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'd52e1661-01fd-5965-8840-1fcad7a3597a', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
