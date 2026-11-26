-- A local session addressed by the first eight characters of its id.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '94ef3972-0278-59b4-b0cf-d94e585d37ad', 'sessions_http_stop_post_prefix_ref/subject', '21000000-0000-4000-8000-000000000002', 'claude', '5e00c856-fdba-502e-b86d-6c0a4daa30f5', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
