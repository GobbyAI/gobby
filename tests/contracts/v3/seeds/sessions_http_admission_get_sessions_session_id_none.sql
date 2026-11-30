-- One local session, read by id.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '4ffeb446-3d0a-59f1-a270-7ab61da97d87', 'sessions_http_admission_get_sessions_session_id_none/subject', '21000000-0000-4000-8000-000000000002', 'claude', '50edf39f-5e3b-5629-abd7-352e62107457', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
