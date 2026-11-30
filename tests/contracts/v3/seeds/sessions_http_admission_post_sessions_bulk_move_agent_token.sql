-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'f1b15701-7870-54d2-8053-1ed54bc7776d';
-- One moved session, one unknown id and one malformed id.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '09ea496b-b531-588a-aa1d-af25c2c5ee64', 'sessions_http_admission_post_sessions_bulk_move_agent_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', '927067bb-1b40-514d-833e-f18405ed2fd7', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
