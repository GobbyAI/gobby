-- One local session, read by id.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '7f72d330-b35d-5a60-abcd-1fdebc0d79b3', 'sessions_http_admission_get_sessions_session_id_api_key_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'dbbdaa99-75b3-5b2a-8968-cd82f6f487b4', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
