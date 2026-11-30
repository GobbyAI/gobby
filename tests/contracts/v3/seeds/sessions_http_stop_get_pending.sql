-- A local session with one pending stop signal.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'eafce656-5c9a-545c-935d-0d5c25380653', 'sessions_http_stop_get_pending/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'e952aa25-c648-530f-a3d7-4a7a3f60d05c', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_stop_signals (session_id, source, reason, requested_at)
VALUES ('eafce656-5c9a-545c-935d-0d5c25380653', 'synthetic', 'Synthetic stop.', '2026-01-01T00:00:00+00:00');
