-- A local session with one pending stop signal.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '29e4cd21-3e65-512d-bef9-0576eba0b853', 'sessions_http_admission_get_sessions_session_id_stop_api_key/subject', '21000000-0000-4000-8000-000000000002', 'claude', '2f042e6b-7d86-58fe-b01d-3faf81a42880', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_stop_signals (session_id, source, reason, requested_at)
VALUES ('29e4cd21-3e65-512d-bef9-0576eba0b853', 'synthetic', 'Synthetic stop.', '2026-01-01T00:00:00+00:00');
