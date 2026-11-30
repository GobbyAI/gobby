-- One local session holding one variable, read back by name.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '7a7e4e30-0951-560f-9d60-e33c12919e2b', 'sessions_http_admission_post_sessions_variables_get_break_glass_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', '0985381c-e4ea-58e4-95a7-beba5b9c0f7d', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_variables (session_id, variables)
VALUES ('7a7e4e30-0951-560f-9d60-e33c12919e2b', '{"synthetic_flag": true}');
