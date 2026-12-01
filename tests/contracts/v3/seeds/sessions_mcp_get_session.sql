-- One expired local session.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'f98b1557-c572-5e79-88f3-bcd337f094ca', 'sessions_mcp_get_session/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'b9f7dd5a-efe9-5296-b17a-60e543e7a135', 'expired', 1, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00';
