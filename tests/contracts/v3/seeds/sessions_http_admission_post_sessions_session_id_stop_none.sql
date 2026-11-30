-- One local session with no stop signal, signalled to stop.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'b2d41fb7-6bbb-55ea-9c06-456b9784dce2', 'sessions_http_admission_post_sessions_session_id_stop_none/subject', '21000000-0000-4000-8000-000000000002', 'claude', '32d46535-d9c8-52d4-91a3-b3c0b31ad129', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
