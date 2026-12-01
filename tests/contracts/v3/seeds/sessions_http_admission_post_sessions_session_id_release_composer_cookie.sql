-- One local session with no terminal row, its composer released.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '37303058-4db4-5a30-b1e8-fc7a5c88b2a6', 'sessions_http_admission_post_sessions_session_id_release_composer_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'f44c9bef-dc07-5ac7-a0f8-db64662fa45d', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
