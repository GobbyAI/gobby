-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '190dc540-640e-5441-8450-d5cdb1b145d6';
-- One local session over a one-commit checkout; the operator approves one file.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'bc140257-86b7-57e5-a52a-fe7a3b95044b', 'sessions_http_admission_post_sessions_session_ref_dirty_path_approvals_own_session_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', '639a50b6-c3dc-5346-a50e-dfc8f171aebc', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
