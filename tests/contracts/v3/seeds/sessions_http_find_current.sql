-- One local session found by its external id, source and project.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '8bb5ddbd-fb95-58f2-b90b-25abd17a27b8', 'sessions_http_find_current/subject', '21000000-0000-4000-8000-000000000002', 'claude', '2f84c786-7dbe-5b6e-bc1d-0a59d5af55ba', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
