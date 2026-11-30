-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'a52c4c26-862f-53ae-8374-ac6415e77f63';
-- A local session with one pending stop signal.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'e5b221a3-f746-5811-b84e-42c22f48090b', 'sessions_http_admission_get_sessions_session_id_stop_managed_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'a6c845c9-d2f2-5938-8306-556b0c444b55', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_stop_signals (session_id, source, reason, requested_at)
VALUES ('e5b221a3-f746-5811-b84e-42c22f48090b', 'synthetic', 'Synthetic stop.', '2026-01-01T00:00:00+00:00');
