-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'b669e7f3-8948-5ba0-8349-86ecd56f4dbd';
-- One local session given a summary path.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '06a23c99-54a1-579b-a35b-983f4b451171', 'sessions_http_admission_post_sessions_update_summary_managed_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', '623fa0ef-9db2-5da5-8167-6299a3d5dd51', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
