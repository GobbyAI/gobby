-- One local session holding one variable, read back by name.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'dbd7287e-1cb7-5374-9116-5292b8cfd1b5', 'sessions_http_admission_post_sessions_variables_get_local_operator/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'ee38bd8e-a0b7-5d82-bf9a-7692d2e6c742', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_variables (session_id, variables)
VALUES ('dbd7287e-1cb7-5374-9116-5292b8cfd1b5', '{"synthetic_flag": true}');
