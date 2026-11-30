-- A session whose created_at carries a -05:00 offset, over a one-commit checkout.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'de987552-2306-5df5-8d58-902b47452b94', 'sessions_http_get_time_bounds/subject', '21000000-0000-4000-8000-000000000002', 'claude', '4c19d3b7-5e40-57e2-829e-1e767f7407c3', 'active', 1, TRUE, '2025-12-31T19:00:00-05:00', '2026-01-01T00:00:30+00:00', '2026-01-01T00:00:30+00:00';
