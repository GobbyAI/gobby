-- A session with no token events.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '96b6320d-3fd9-5f56-a2c4-d8340245404a', 'sessions_http_admission_get_sessions_session_id_token_events_break_glass_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'ea019704-45c4-50e8-b996-62e8d4852c68', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
