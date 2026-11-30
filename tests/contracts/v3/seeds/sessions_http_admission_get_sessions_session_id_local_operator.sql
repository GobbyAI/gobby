-- One local session, read by id.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '8f5b8c12-dc9b-51a7-aa12-59bd981547aa', 'sessions_http_admission_get_sessions_session_id_local_operator/subject', '21000000-0000-4000-8000-000000000002', 'claude', '291f011b-a012-53e9-a85d-fc22c449b0a5', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
