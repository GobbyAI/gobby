-- Two expired sessions in the case's project.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'af2d5063-48c1-51d5-9b03-d17b451a91d8', 'sessions_mcp_list_sessions/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'a561437a-2019-585c-806b-74ed68901691', 'expired', 1, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00';
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '0ede6e17-8b09-5fa6-a333-215dcc783d1c', 'sessions_mcp_list_sessions/second', '21000000-0000-4000-8000-000000000002', 'claude', 'a561437a-2019-585c-806b-74ed68901691', 'expired', 2, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00';
