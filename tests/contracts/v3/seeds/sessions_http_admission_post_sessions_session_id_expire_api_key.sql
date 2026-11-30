-- One active local session with no terminal context and no terminal row.
-- Its last activity is a fixed future time, so no expiry pass of the run daemon idles or expires it.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'd1ad91dc-a8b4-5bad-9b75-9124adf39ad5', 'sessions_http_admission_post_sessions_session_id_expire_api_key/subject', '21000000-0000-4000-8000-000000000002', 'claude', '524cc614-801e-53de-8bc0-b1c9364ffb2c', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00';
