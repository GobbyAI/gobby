-- One local session, read by id.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '099bd0d4-2e93-53b0-b931-f68b7899c878', 'sessions_http_get/subject', '21000000-0000-4000-8000-000000000002', 'claude', '1dcf9c23-bffe-5d3d-aa74-f486a6c165f3', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
