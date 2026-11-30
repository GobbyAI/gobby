-- One local session with one pending stop signal, cleared.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '5e213ad4-8b1b-54e5-8f14-b7d98e2208ad', 'sessions_http_admission_delete_sessions_session_id_stop_machine_key_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', '2f010bba-e327-5a84-b340-2193514dd8eb', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_stop_signals (session_id, source, reason, requested_at)
VALUES ('5e213ad4-8b1b-54e5-8f14-b7d98e2208ad', 'synthetic', 'Synthetic stop.', '2026-01-01T00:00:00+00:00');
