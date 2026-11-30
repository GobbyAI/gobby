-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'c9ec7f77-85fa-5ed7-9614-08f11331a4dc';
-- One local session with no stop signal, signalled to stop.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '7e4df6ea-044f-56f8-8f27-a53055eef593', 'sessions_http_admission_post_sessions_session_id_stop_agent_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', '5ec9eab9-8357-5ea0-abbe-0874eae3ccef', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
