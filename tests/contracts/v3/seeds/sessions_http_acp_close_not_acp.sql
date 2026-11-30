-- One local terminal session, which is not an ACP session.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'ebc587ba-f8dd-5a92-b6f7-e3d037e6bbd8', 'sessions_http_acp_close_not_acp/subject', '21000000-0000-4000-8000-000000000002', 'claude', '15b32607-80f1-569c-a62d-57d5c45d40ca', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
