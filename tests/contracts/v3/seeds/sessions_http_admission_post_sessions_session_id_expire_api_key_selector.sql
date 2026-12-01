-- One active local session with no terminal context and no terminal row.
-- Its last activity is a fixed future time, so no expiry pass of the run daemon idles or expires it.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '1aeae7c4-c06d-576b-8d6f-830df8ffbc66', 'sessions_http_admission_post_sessions_session_id_expire_api_key_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', '7e2bcd44-abb2-587d-bfbf-aa60e8725d62', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00';
