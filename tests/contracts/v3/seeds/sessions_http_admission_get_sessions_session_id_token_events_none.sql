-- A session with no token events.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'c5a609a9-5a19-5f7c-9451-b750327eef2e', 'sessions_http_admission_get_sessions_session_id_token_events_none/subject', '21000000-0000-4000-8000-000000000002', 'claude', '33e97f97-b6bc-522a-90f8-32b3304b8018', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
