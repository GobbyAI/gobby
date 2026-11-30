-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'beab2397-852b-5f44-b895-a4afe87443f7';
-- A session over a checkout with one modified file, diffed.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'deab3906-d651-583a-b62e-83d73ee7850b', 'sessions_http_admission_get_sessions_session_id_changes_diff_managed_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', '055a41d3-333a-5e0f-83d4-3aab496b73cf', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
