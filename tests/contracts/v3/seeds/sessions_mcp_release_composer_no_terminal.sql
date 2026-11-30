-- One expired local session with no terminal row.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'fc99d2ff-ea6f-55ec-9417-770b1c5744dc', 'sessions_mcp_release_composer_no_terminal/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'd0885ed0-a80a-5591-8a83-80f1a21ecca0', 'expired', 1, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00';
