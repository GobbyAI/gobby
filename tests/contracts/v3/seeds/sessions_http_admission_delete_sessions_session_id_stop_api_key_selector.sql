-- One local session with one pending stop signal, cleared.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'e07dd99a-c863-5c71-b478-4267dee392fd', 'sessions_http_admission_delete_sessions_session_id_stop_api_key_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', '3d4d6048-915e-5df6-8f22-0270d8cad742', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_stop_signals (session_id, source, reason, requested_at)
VALUES ('e07dd99a-c863-5c71-b478-4267dee392fd', 'synthetic', 'Synthetic stop.', '2026-01-01T00:00:00+00:00');
