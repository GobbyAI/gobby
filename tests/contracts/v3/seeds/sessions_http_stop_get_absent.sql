-- A local session with no stop signal.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'cbfefcdd-9307-5e58-9072-85b0f2831fa0', 'sessions_http_stop_get_absent/subject', '21000000-0000-4000-8000-000000000002', 'claude', '84689ec3-7330-5f8e-8587-1816d145c6d0', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
