-- One local terminal session, which is not an ACP session.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'd15d4436-c86f-5f63-b027-2239a420cb13', 'sessions_http_acp_delete_not_acp/subject', '21000000-0000-4000-8000-000000000002', 'claude', '0e523a92-b0b5-5fc0-b8b7-e4527a985f70', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
