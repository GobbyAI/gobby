-- One local session, read by id.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'ef460bab-2685-5cdd-bbef-e95e57e9cc3b', 'sessions_http_admission_get_sessions_session_id_api_key/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'dcf36dc1-c480-56da-acc9-2b77d7c74282', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
