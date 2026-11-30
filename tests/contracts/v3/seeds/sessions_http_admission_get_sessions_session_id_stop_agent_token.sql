-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '56a5f75e-a4ea-5b2c-a743-08366d0dd886';
-- A local session with one pending stop signal.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '29d4ee30-e4aa-5811-94fd-bb9b5747d6f5', 'sessions_http_admission_get_sessions_session_id_stop_agent_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', '19f8f2bb-6de8-5918-bfa2-cb64c9166cc7', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_stop_signals (session_id, source, reason, requested_at)
VALUES ('29d4ee30-e4aa-5811-94fd-bb9b5747d6f5', 'synthetic', 'Synthetic stop.', '2026-01-01T00:00:00+00:00');
