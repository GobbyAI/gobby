-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '8609c9b1-e69a-5e01-9e97-87552671a6b8';
-- A local session with one pending stop signal.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'c33c8f0d-2ffc-5ff8-9223-712c6068ff1b', 'sessions_http_admission_get_sessions_session_id_stop_own_session_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'af6f03e4-0168-52b3-b728-9033d11f4e46', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_stop_signals (session_id, source, reason, requested_at)
VALUES ('c33c8f0d-2ffc-5ff8-9223-712c6068ff1b', 'synthetic', 'Synthetic stop.', '2026-01-01T00:00:00+00:00');
