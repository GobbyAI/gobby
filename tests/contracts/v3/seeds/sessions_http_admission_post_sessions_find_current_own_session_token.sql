-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '65dc5424-0228-5952-a93f-ca379a7648d9';
-- One local session found by its external id, source and project.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '9b216aae-223d-5286-bf63-12dac1cabf37', 'sessions_http_admission_post_sessions_find_current_own_session_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', '2cccf731-709c-56ba-b94e-e50824d47ac4', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
