-- A local session addressed by the first eight characters of its id.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '28daeadf-3201-550f-8093-c9646b03b52f', 'sessions_http_stop_get_prefix_ref/subject', '21000000-0000-4000-8000-000000000002', 'claude', '453b68d3-5821-5d10-bac6-d5f67cef94e5', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
