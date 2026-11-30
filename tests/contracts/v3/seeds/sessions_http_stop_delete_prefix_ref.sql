-- A local session addressed by the first eight characters of its id.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '705f8cd9-39ad-59f8-8d40-8cfb5e8d186c', 'sessions_http_stop_delete_prefix_ref/subject', '21000000-0000-4000-8000-000000000002', 'claude', '28d8ce5c-4db1-5ca3-b07c-e6d6c6f98e4c', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
