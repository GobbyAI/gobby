-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '8ae0f4b7-41d0-5898-b1a0-2fb6b892a214';
-- One local session given a summary path.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'c85a2f9b-31ac-51f8-b097-ed41f1de6f90', 'sessions_http_admission_post_sessions_update_summary_agent_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'ccf68438-8f82-5ea7-9fc8-608e8729b041', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
