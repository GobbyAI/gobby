-- A session over a checkout with one modified file.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'ba4bb26c-bcdf-5099-b8e1-59e8143b0834', 'sessions_http_admission_get_sessions_session_id_changes_api_key/subject', '21000000-0000-4000-8000-000000000002', 'claude', '238e1ce0-e335-5097-86d3-bc387788fa3f', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
