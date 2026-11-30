-- A session token of one session sets a variable on another local session.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '4b7253f2-42e1-5ec4-9ba4-681eb0c1e010', 'sessions_http_variables_set_other_session/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'f7f5d2ea-b35b-5a9e-ae24-ec5adf896146', 'active', 2, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
