-- Two sessions in the case project, listed by project.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'f71a719a-a157-5013-a902-207f668897c0', 'sessions_http_admission_get_sessions_api_key/first', '21000000-0000-4000-8000-000000000002', 'claude', 'a4f51d8a-e7fe-532e-9c9d-703d26771039', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'a55d157a-12b6-5573-802c-307736a0a274', 'sessions_http_admission_get_sessions_api_key/second', '21000000-0000-4000-8000-000000000002', 'claude', 'a4f51d8a-e7fe-532e-9c9d-703d26771039', 'active', 2, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:01:00+00:00', '2026-01-01T00:01:00+00:00';
