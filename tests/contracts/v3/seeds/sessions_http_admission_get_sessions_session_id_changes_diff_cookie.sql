-- A session over a checkout with one modified file, diffed.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '03db4321-5e31-5e10-ad6c-4491f76a549c', 'sessions_http_admission_get_sessions_session_id_changes_diff_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', '7a00976f-2122-5876-81f9-2db05fa830d4', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
