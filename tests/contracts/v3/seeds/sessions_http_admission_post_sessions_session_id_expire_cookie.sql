-- One active local session with no terminal context and no terminal row.
-- Its last activity is a fixed future time, so no expiry pass of the run daemon idles or expires it.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'be083ef1-5f0d-547e-9a5e-6f8f8b9681e6', 'sessions_http_admission_post_sessions_session_id_expire_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'd1a744ad-b3d4-59b4-ab91-a91cea72fb63', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00';
