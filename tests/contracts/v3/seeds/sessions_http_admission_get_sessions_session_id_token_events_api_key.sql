-- A session with no token events.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '2d384a94-3331-5e72-8096-a9881a1a01aa', 'sessions_http_admission_get_sessions_session_id_token_events_api_key/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'e3bfa81b-97c7-5d88-bef2-66e202dd75c1', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
