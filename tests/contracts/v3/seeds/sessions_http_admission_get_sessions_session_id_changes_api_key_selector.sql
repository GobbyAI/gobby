-- A session over a checkout with one modified file.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'b9d09d7a-5020-5af5-8619-36c544105a33', 'sessions_http_admission_get_sessions_session_id_changes_api_key_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', '265f5762-3575-5230-9252-ea1d4c8abb7d', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
