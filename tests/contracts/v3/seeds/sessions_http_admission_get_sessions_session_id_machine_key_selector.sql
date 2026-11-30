-- One local session, read by id.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'b8831e22-8c39-537b-92ec-8511a15a3c9e', 'sessions_http_admission_get_sessions_session_id_machine_key_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', '8a17530f-8617-50fe-8928-14ba8d0fc07a', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
