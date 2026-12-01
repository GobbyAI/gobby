-- One local session given a summary path.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'd0c3a2a0-f554-5ba5-9306-2f81a95357c2', 'sessions_http_admission_post_sessions_update_summary_api_key/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'c3d7448b-b0b2-5a30-8b3b-f74b697d53b7', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
