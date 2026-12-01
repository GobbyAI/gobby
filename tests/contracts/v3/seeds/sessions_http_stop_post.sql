-- One local session with no stop signal, signalled to stop.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '5da8b4b2-ee71-515d-b84c-cbd7eaa8f023', 'sessions_http_stop_post/subject', '21000000-0000-4000-8000-000000000002', 'claude', '751969a5-0816-59ee-a22f-8762647bbdb9', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
