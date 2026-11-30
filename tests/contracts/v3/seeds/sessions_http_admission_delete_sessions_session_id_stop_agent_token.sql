-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '8cd8d7a0-7977-563f-9407-24303beb0dee';
-- One local session with one pending stop signal, cleared.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'bb8755fa-16e9-5e23-87ff-0611d4c19445', 'sessions_http_admission_delete_sessions_session_id_stop_agent_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', '61d6b163-85bc-5b02-b05f-4cb358537b6e', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_stop_signals (session_id, source, reason, requested_at)
VALUES ('bb8755fa-16e9-5e23-87ff-0611d4c19445', 'synthetic', 'Synthetic stop.', '2026-01-01T00:00:00+00:00');
