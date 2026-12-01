-- One local session holding one variable, read back by name.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '849a213a-f940-5e32-b5ed-fd33b675ecf8', 'sessions_http_admission_post_sessions_variables_get_none/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'd991554a-9426-5ea9-ba07-df477d2d42f1', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_variables (session_id, variables)
VALUES ('849a213a-f940-5e32-b5ed-fd33b675ecf8', '{"synthetic_flag": true}');
