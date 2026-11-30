-- One local session with no terminal row, its composer released.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '92d29f52-e00e-5418-8bf3-7649d52fb3a4', 'sessions_http_admission_post_sessions_session_id_release_composer_none/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'd7f001f0-d843-5639-8c90-a23dfedf453a', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
