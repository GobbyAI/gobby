-- One local session given a summary path.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '7326e919-4da8-5765-ad66-9cd728ac710f', 'sessions_http_admission_post_sessions_update_summary_api_key_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'c2cb7d29-e7ce-57bc-a715-4992a6ea3db8', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
