-- A session over a checkout with one modified file.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '1b802133-763b-5be3-a977-8b10f20c5569', 'sessions_http_admission_get_sessions_session_id_changes_local_operator/subject', '21000000-0000-4000-8000-000000000002', 'claude', '9e8d6d98-4126-5711-a66c-f299a998c792', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
