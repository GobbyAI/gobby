-- One moved session, one unknown id and one malformed id.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '96162b35-aa80-5a9a-b5b6-869160881da8', 'sessions_http_admission_post_sessions_bulk_move_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', '8b7621e0-8ded-5f8c-a966-7b086a8c4639', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
