-- One active local session paused.
-- Its last activity is a fixed future time, so no expiry pass of the run daemon idles or expires it.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '7866ea4b-751d-528e-a7cb-29629e2f2b63', 'sessions_http_admission_post_sessions_update_status_api_key_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', '7e01911a-a298-5127-8414-4cfda1d30029', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00';
