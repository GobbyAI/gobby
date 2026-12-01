-- One local session with one pending stop signal, cleared.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'e2c90fc5-e29b-5aba-810e-8fdfa8068ccf', 'sessions_http_admission_delete_sessions_session_id_stop_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', '5fbd285b-b0da-5717-97e4-de225fee1da1', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_stop_signals (session_id, source, reason, requested_at)
VALUES ('e2c90fc5-e29b-5aba-810e-8fdfa8068ccf', 'synthetic', 'Synthetic stop.', '2026-01-01T00:00:00+00:00');
