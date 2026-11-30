-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '73c36fd4-4f98-52e3-a216-f0f7cbd556d0';
-- One local session with no terminal row, its composer released.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'a59d1089-124c-515f-a7bc-0b2bd3e727dd', 'sessions_http_admission_post_sessions_session_id_release_composer_agent_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', '479008f5-c824-591a-affe-f2534d3cc53f', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
