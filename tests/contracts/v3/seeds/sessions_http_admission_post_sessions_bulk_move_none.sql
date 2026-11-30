-- One moved session, one unknown id and one malformed id.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '247639b3-c14e-5bd4-a63c-aa4ce2840dd5', 'sessions_http_admission_post_sessions_bulk_move_none/subject', '21000000-0000-4000-8000-000000000002', 'claude', '78d6a324-e1ea-5943-85a7-66d800c2d77a', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
