-- One local session with no stop signal, signalled to stop.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '46504825-8288-55a8-b40c-61721de7f679', 'sessions_http_admission_post_sessions_session_id_stop_machine_key_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'eaa3b829-87a9-5d69-adf4-94c25f453d73', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
