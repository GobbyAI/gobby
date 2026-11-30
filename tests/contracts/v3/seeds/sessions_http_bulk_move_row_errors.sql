-- One moved session, one unknown id and one malformed id.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '06eebc83-82c0-5a8e-8317-a11627b39b19', 'sessions_http_bulk_move_row_errors/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'a6af09dc-98a3-5458-a920-bd60ba4fcde5', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
