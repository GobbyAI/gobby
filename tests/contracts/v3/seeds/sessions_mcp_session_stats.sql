-- One expired session in the case's project.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '95c0c923-6047-5038-a0ac-aaec3941d9e0', 'sessions_mcp_session_stats/subject', '21000000-0000-4000-8000-000000000002', 'claude', '3e57ad3a-6f54-56c9-bb56-bd8a48a67334', 'expired', 1, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00';
