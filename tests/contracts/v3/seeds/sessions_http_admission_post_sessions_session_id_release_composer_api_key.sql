-- One local session with no terminal row, its composer released.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'c72ce601-68c4-556d-90f5-2ab3798dfbbb', 'sessions_http_admission_post_sessions_session_id_release_composer_api_key/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'e32608a9-86ba-5844-a028-84ad71c29071', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
