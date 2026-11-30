-- One local session, read by id.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'b8f1df43-0b3f-5deb-b4aa-ae4ed551436b', 'sessions_http_admission_get_sessions_session_id_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', '07e21d8d-03a9-52ac-916f-ad00bee1eb1b', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
