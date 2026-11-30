-- Two sessions in the case project, listed by project.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'd40fb7e6-3103-552c-b682-039f01ec1519', 'sessions_http_admission_get_sessions_cookie_case/first', '21000000-0000-4000-8000-000000000002', 'claude', '155429f7-621a-5b2c-a17f-b2a5b7b04019', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'cfc46b36-2166-59ac-b232-6029d91e0f47', 'sessions_http_admission_get_sessions_cookie_case/second', '21000000-0000-4000-8000-000000000002', 'claude', '155429f7-621a-5b2c-a17f-b2a5b7b04019', 'active', 2, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:01:00+00:00', '2026-01-01T00:01:00+00:00';
