-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '540b3f85-eb6b-5107-bfa5-ee0da5cab6a9';
-- One local session given a summary path.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '9376d986-c078-5583-b52d-dffdfe1d75d8', 'sessions_http_admission_post_sessions_update_summary_own_session_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', '46042b11-7b34-5e5e-bd1d-7bba74605bfd', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
