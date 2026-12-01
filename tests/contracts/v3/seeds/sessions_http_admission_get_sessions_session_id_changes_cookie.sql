-- A session over a checkout with one modified file.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'dbdd7cf5-5e05-5ede-a69a-0c2b3dc62a47', 'sessions_http_admission_get_sessions_session_id_changes_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', '0f695ca3-1255-5214-bcd0-9f40cf68f0cc', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
