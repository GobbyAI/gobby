-- Two sessions in the case project, listed by project.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'c1a79598-3102-5d8f-83fe-f64bea4c947b', 'sessions_http_admission_get_sessions_machine_key_selector/first', '21000000-0000-4000-8000-000000000002', 'claude', 'fd0404bd-b4d7-55e2-b686-20269eef3ad5', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '3a145584-b0fc-5ace-8649-5ec1875d4724', 'sessions_http_admission_get_sessions_machine_key_selector/second', '21000000-0000-4000-8000-000000000002', 'claude', 'fd0404bd-b4d7-55e2-b686-20269eef3ad5', 'active', 2, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:01:00+00:00', '2026-01-01T00:01:00+00:00';
