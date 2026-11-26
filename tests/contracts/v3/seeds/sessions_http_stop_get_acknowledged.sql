-- A local session whose one stop signal is acknowledged.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'c9502ef6-9d22-5f8f-9d89-99286ba34ff0', 'sessions_http_stop_get_acknowledged/subject', '21000000-0000-4000-8000-000000000002', 'claude', '75b89b49-7d38-5d0c-95f4-33d5927d7cca', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_stop_signals (session_id, source, reason, requested_at, acknowledged_at)
VALUES ('c9502ef6-9d22-5f8f-9d89-99286ba34ff0', 'synthetic', 'Synthetic stop.', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:05+00:00');
