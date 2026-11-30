-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '534d0638-aa44-569d-9ff1-00eebabeb408';
-- One active local session with no terminal context and no terminal row.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'cf743662-c52f-5733-9a2f-5c18ef47e50e', 'sessions_http_admission_post_sessions_session_id_expire_agent_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', '12487702-8a74-570d-a2e0-aeccfb7a967b', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
