-- One local session given a summary path.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'c1ede3b0-69d6-5f16-895c-ea578bfecd77', 'sessions_http_update_summary/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'fa56b3ec-a92e-5c90-b0a0-6b9fafdbfd10', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
