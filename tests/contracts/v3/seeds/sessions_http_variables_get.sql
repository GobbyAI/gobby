-- One local session holding one variable, read back by name.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '7c7f750b-f8da-54b1-9195-d0d49f9b3fd0', 'sessions_http_variables_get/subject', '21000000-0000-4000-8000-000000000002', 'claude', '708f6da5-f73f-536d-b72a-9a928a511a78', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_variables (session_id, variables)
VALUES ('7c7f750b-f8da-54b1-9195-d0d49f9b3fd0', '{"synthetic_flag": true}');
