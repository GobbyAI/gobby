-- One moved session, one unknown id and one malformed id.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'dee7b985-39d1-532a-87da-1779bbbcf15c', 'sessions_http_admission_post_sessions_bulk_move_local_operator/subject', '21000000-0000-4000-8000-000000000002', 'claude', '8ae3a946-6409-5c0b-8c58-46461b86512f', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
