-- A session with no token events.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '4f423521-6447-5fa8-9d71-60580279b3ef', 'sessions_http_admission_get_sessions_session_id_token_events_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', '92d8da93-c66e-5130-b726-c1d19cf18c53', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
