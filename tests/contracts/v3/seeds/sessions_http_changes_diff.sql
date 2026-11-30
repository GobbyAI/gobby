-- A session over a checkout with one modified file, diffed.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '46d62c97-3c73-598f-88c0-1bebaf63ea88', 'sessions_http_changes_diff/subject', '21000000-0000-4000-8000-000000000002', 'claude', '65028711-2c8e-5941-9829-cb3f01be9e19', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
