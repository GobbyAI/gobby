-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '29ad42f5-e12f-5090-98c2-0c1a09705fe5';
-- One local session with one pending stop signal, cleared.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'e2aa767d-4bfd-5da9-b034-4d4761f908ef', 'sessions_http_admission_delete_sessions_session_id_stop_managed_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', '1b3ceeb2-e6b5-533e-9d50-ce81161c05cf', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_stop_signals (session_id, source, reason, requested_at)
VALUES ('e2aa767d-4bfd-5da9-b034-4d4761f908ef', 'synthetic', 'Synthetic stop.', '2026-01-01T00:00:00+00:00');
