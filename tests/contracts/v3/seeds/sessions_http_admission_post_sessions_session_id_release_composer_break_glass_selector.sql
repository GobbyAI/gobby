-- One local session with no terminal row, its composer released.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'ededa37b-43a8-558b-8fa1-12ee947bc7e4', 'sessions_http_admission_post_sessions_session_id_release_composer_break_glass_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', '9386afbc-8950-520d-8b29-2f1e565def48', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
