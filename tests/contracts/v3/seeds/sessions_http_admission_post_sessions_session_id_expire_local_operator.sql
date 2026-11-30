-- One active local session with no terminal context and no terminal row.
-- Its last activity is a fixed future time, so no expiry pass of the run daemon idles or expires it.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'd4d926cd-e0c8-5b30-9043-f61ffa5bc67d', 'sessions_http_admission_post_sessions_session_id_expire_local_operator/subject', '21000000-0000-4000-8000-000000000002', 'claude', '132185f5-9c13-57d1-a205-40b2adb16f09', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00';
