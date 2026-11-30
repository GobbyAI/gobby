-- One local session with no terminal row, its composer released.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '9cb9e644-3414-5ec0-b1cb-3233af3538ba', 'sessions_http_admission_post_sessions_session_id_release_composer_machine_key_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'bf859f4a-8487-5870-a647-dd58a97b7b1a', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
