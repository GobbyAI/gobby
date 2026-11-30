-- One local session; the read names a scope the route does not know.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '5752f2ba-3844-5637-9831-45d58da8f588', 'sessions_http_variables_get_invalid_scope/subject', '21000000-0000-4000-8000-000000000002', 'claude', '4fa9ea9b-aa44-5d47-a6e9-fd42f0fa64ee', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
