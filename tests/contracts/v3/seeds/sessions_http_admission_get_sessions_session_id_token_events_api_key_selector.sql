-- A session with no token events.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'f7993d66-97ae-54a8-9f6a-c9fbb79b4b17', 'sessions_http_admission_get_sessions_session_id_token_events_api_key_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', '25c9037d-589d-5326-a0d9-3e3a756cb4dc', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
