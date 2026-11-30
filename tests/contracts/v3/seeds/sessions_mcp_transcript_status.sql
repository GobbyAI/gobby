-- One expired local session with no transcript archive.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '6a81193e-509d-513c-8fea-5b2d85b3c557', 'sessions_mcp_transcript_status/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'ab9de316-f37e-51e1-a2d8-92e96ad7a853', 'expired', 1, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00';
