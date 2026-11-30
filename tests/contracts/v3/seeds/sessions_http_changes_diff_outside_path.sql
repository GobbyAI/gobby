-- A session over a checkout; the diff names a path outside it.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '3d14256e-9514-5a32-ad8a-9ab51e2dd760', 'sessions_http_changes_diff_outside_path/subject', '21000000-0000-4000-8000-000000000002', 'claude', '73d63e48-8fd0-54c0-bad5-62993dea2a3e', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
