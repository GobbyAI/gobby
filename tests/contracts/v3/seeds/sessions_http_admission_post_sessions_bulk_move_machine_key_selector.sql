-- One moved session, one unknown id and one malformed id.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '32ff2395-0ad9-5ed6-86f2-19f9e0fe486c', 'sessions_http_admission_post_sessions_bulk_move_machine_key_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'f5dfa576-e1a1-5d45-a362-8c66c124f69a', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
