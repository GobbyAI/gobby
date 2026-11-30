-- One local session holding one variable, read back by name.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'fd5546d1-b613-550f-b3ed-1c2c8907a024', 'sessions_http_admission_post_sessions_variables_get_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', '6b16e11e-82d8-5d77-b845-21bbd7d13c5c', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_variables (session_id, variables)
VALUES ('fd5546d1-b613-550f-b3ed-1c2c8907a024', '{"synthetic_flag": true}');
