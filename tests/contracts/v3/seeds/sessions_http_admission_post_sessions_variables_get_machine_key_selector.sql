-- One local session holding one variable, read back by name.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'f716e910-9592-5138-b5b9-2f6076d54e44', 'sessions_http_admission_post_sessions_variables_get_machine_key_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'f52a655d-e31c-5dd4-8d5a-f96bfbef2b28', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_variables (session_id, variables)
VALUES ('f716e910-9592-5138-b5b9-2f6076d54e44', '{"synthetic_flag": true}');
