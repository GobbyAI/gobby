-- A local session; the request carries no credential.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '7c3d0837-eb4b-51ea-bd46-1dec83c870b9', 'sessions_http_transcript_status_no_credential/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'b9133da6-8f7e-533d-90ff-8d1ab8dcbfe0', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
