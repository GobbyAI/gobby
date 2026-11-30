-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '3c04e026-675f-5bef-af40-a129b9e7bbac';
-- One local terminal session, which is not an ACP session.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '1fdc7448-eada-5009-a0ad-557c3880f025', 'sessions_http_admission_post_sessions_session_id_acp_close_managed_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', '1300834a-0db1-5825-8d10-1a56ca33158e', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
