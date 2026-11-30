-- Two sessions in the case project, listed by project.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '26d3f136-5630-5926-9c2e-98535b5f6eda', 'sessions_http_admission_get_sessions_local_operator/first', '21000000-0000-4000-8000-000000000002', 'claude', 'b0d8b345-8b47-5e54-bc4f-74304a62bb73', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '4bd2467e-8985-50a6-b94b-605a984a6d93', 'sessions_http_admission_get_sessions_local_operator/second', '21000000-0000-4000-8000-000000000002', 'claude', 'b0d8b345-8b47-5e54-bc4f-74304a62bb73', 'active', 2, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:01:00+00:00', '2026-01-01T00:01:00+00:00';
