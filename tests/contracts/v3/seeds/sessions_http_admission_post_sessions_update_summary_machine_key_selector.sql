-- One local session given a summary path.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '5acbee04-aa5e-509b-8aa5-ad271f90a109', 'sessions_http_admission_post_sessions_update_summary_machine_key_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', '1261b322-eee7-52d5-a061-edacb35c7f17', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
