-- One local session over a one-commit checkout; the approval names a missing file.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '9f435bd6-9c36-52ae-9a5e-99820e894f29', 'sessions_http_dirty_path_missing_file/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'dd123866-dee7-539c-8395-a8ad3416b9b9', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
