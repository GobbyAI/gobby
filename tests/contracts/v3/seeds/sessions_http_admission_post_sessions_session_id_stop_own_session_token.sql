-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '0272bdbf-17f2-5c44-8938-8c31787f36ea';
-- One local session with no stop signal, signalled to stop.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '6b94d81f-687d-5cea-a389-a0fcc50af54c', 'sessions_http_admission_post_sessions_session_id_stop_own_session_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', '0f367aec-8f5c-5584-958a-c4059a001ebf', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
