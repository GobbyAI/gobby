-- One local session holding one variable, read back by name.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '084c63b0-7df4-5e5f-89e6-1f62c7d85a3b', 'sessions_http_admission_post_sessions_variables_get_api_key/subject', '21000000-0000-4000-8000-000000000002', 'claude', '35777aad-4f31-5ff1-8edd-f9e9efca172a', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_variables (session_id, variables)
VALUES ('084c63b0-7df4-5e5f-89e6-1f62c7d85a3b', '{"synthetic_flag": true}');
