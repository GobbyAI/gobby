-- One local session with no terminal row, its composer released.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '8ae46d8d-6ae0-5b06-867e-90cfbbdc3e49', 'sessions_http_admission_post_sessions_session_id_release_composer_api_key_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', '17c17921-6b92-5801-be9c-15f4f578c2d4', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
