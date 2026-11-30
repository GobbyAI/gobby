-- An expired local session in a checkout with the base history.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '61eba0dd-cb3e-58b0-829c-34320b8dfe95', 'sessions_mcp_commits_time_bounds/subject', '21000000-0000-4000-8000-000000000002', 'claude', '3d212964-85c5-59d0-a072-e3d8106deda3', 'expired', 1, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00';
