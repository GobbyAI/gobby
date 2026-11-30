-- One moved session, one unknown id and one malformed id.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '1dcc0628-0097-5d8b-a59e-bc81a39821d6', 'sessions_http_admission_post_sessions_bulk_move_break_glass_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', '866a165c-d4d7-5aa2-9a1b-861b074dbf20', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
