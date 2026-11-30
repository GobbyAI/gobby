-- Another expired session in the caller's project.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '37de5384-ca36-5bbb-8e33-aaff779e7324', 'sessions_mcp_status_line_other_session/subject', '21000000-0000-4000-8000-000000000002', 'claude', '6996618a-89ac-5318-9425-5f94b3df189f', 'expired', 2, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00';
