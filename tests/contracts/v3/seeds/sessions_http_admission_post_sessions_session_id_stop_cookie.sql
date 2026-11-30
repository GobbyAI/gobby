-- One local session with no stop signal, signalled to stop.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '7e2b050e-45ee-55ae-aaef-3c87f1441bd3', 'sessions_http_admission_post_sessions_session_id_stop_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'b0758f40-7d4b-5127-aa3a-dcb3aa1f1d9e', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
