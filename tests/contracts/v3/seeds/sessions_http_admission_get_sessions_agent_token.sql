-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '1b1fc287-a4a7-5373-bea3-a3b341bd1d71';
-- Two sessions in the case project, listed by project.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '33a3dfcd-d214-5ad9-afd8-325fe0f70b43', 'sessions_http_admission_get_sessions_agent_token/first', '21000000-0000-4000-8000-000000000002', 'claude', 'c6f7da60-4c3e-5978-9c90-90d68bcb7135', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '76b014e8-4eea-5eea-8e54-ccd1a8783f95', 'sessions_http_admission_get_sessions_agent_token/second', '21000000-0000-4000-8000-000000000002', 'claude', 'c6f7da60-4c3e-5978-9c90-90d68bcb7135', 'active', 2, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:01:00+00:00', '2026-01-01T00:01:00+00:00';
