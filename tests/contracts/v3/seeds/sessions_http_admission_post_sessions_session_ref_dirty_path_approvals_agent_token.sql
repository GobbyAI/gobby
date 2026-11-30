-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '77c83e6d-b475-59d9-8468-4bfd5987dbe6';
-- One local session over a one-commit checkout; the operator approves one file.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '327c5cd5-a92b-5eae-8128-564688f26ad2', 'sessions_http_admission_post_sessions_session_ref_dirty_path_approvals_agent_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', '3a02d7e5-07a8-5ed8-8a4a-3b18572eafc6', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
