-- One local session with no stop signal, signalled to stop.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '10264b0d-88cf-59cd-8aaf-2de9b6089e88', 'sessions_http_admission_post_sessions_session_id_stop_api_key/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'faec3695-06a7-5453-a505-e612d7aaf7e3', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
