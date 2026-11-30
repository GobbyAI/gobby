-- One moved session, one unknown id and one malformed id.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'ac3b2d1b-055d-50ad-8902-35016362acb8', 'sessions_http_admission_post_sessions_bulk_move_api_key/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'd8fba866-4887-5fdc-ac47-1220646c93f9', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
