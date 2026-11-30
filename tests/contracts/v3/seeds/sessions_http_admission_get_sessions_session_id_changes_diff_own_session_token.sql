-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'b939ff8f-9baa-5a31-a034-7fea7c942c7b';
-- A session over a checkout with one modified file, diffed.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '1c4c84f9-6de2-5dfd-8443-f4d9a40d22e8', 'sessions_http_admission_get_sessions_session_id_changes_diff_own_session_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', '98aacea2-004b-5531-84ee-27b6518b1e3f', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
