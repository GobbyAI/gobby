-- A session over a checkout with one modified file.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'dfc41d4f-504f-5ba6-bc14-74ad7ddc7e90', 'sessions_http_changes/subject', '21000000-0000-4000-8000-000000000002', 'claude', '413f5542-c6d5-5395-a07d-2b92def2d783', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
