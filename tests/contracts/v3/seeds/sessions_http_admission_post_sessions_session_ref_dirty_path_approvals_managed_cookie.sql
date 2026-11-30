-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '5431bd9b-d4a6-5697-b77a-38d453d337a1';
-- One local session over a one-commit checkout; the operator approves one file.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '50013fb3-191a-5e77-96d1-0623d40b726e', 'sessions_http_admission_post_sessions_session_ref_dirty_path_approvals_managed_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'd9349eea-02a6-5f24-b645-e877308a2fef', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
