-- One local session holding one variable, read back by name.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '080dac19-20e3-55fd-9f0e-40d46b04634b', 'sessions_http_admission_post_sessions_variables_get_api_key_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', '9676a182-b6b2-5317-9945-d65a543cab9e', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_variables (session_id, variables)
VALUES ('080dac19-20e3-55fd-9f0e-40d46b04634b', '{"synthetic_flag": true}');
