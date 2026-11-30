-- One local session over a one-commit checkout; the operator approves one file.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '41347477-e8b6-5647-bcf4-dee1110ff4bc', 'sessions_http_dirty_path_approve/subject', '21000000-0000-4000-8000-000000000002', 'claude', '6987c6a5-82c8-5295-ae3b-4544550e08ab', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
