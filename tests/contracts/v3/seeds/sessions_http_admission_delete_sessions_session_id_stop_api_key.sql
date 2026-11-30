-- One local session with one pending stop signal, cleared.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'd620cbf4-aabd-5955-a181-ffb01e2b3a70', 'sessions_http_admission_delete_sessions_session_id_stop_api_key/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'fefa6994-fe4d-5260-9095-0568a9bbd34d', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_stop_signals (session_id, source, reason, requested_at)
VALUES ('d620cbf4-aabd-5955-a181-ffb01e2b3a70', 'synthetic', 'Synthetic stop.', '2026-01-01T00:00:00+00:00');
