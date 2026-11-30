-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'a417e4ac-dd4c-5635-928c-1efc43fe7162';
-- A session with no token events.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'f53b1942-2546-51e8-9941-a412bc4b9bfa', 'sessions_http_admission_get_sessions_session_id_token_events_own_session_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', '9de0281f-b727-5ac4-b139-c69ae17c6c47', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
