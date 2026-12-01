-- A local session with one pending stop signal.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'e9890e9b-9b01-5b82-bb08-8d8b388d2bb0', 'sessions_http_admission_get_sessions_session_id_stop_machine_key_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', '3783b64e-3b75-5359-a509-1cbd828922f7', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_stop_signals (session_id, source, reason, requested_at)
VALUES ('e9890e9b-9b01-5b82-bb08-8d8b388d2bb0', 'synthetic', 'Synthetic stop.', '2026-01-01T00:00:00+00:00');
