-- One local session with no terminal row, its composer released.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '608a5d67-a3c9-581e-96bf-19c1e6bed8bc', 'sessions_http_admission_post_sessions_session_id_release_composer_local_operator/subject', '21000000-0000-4000-8000-000000000002', 'claude', '52d1403e-4b6c-50f1-9581-b4f3329e411a', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
