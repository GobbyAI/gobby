-- Two sessions in the case project, listed by project.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '3176a5d5-bebd-55e9-bc83-eb252441888f', 'sessions_http_admission_get_sessions_none/first', '21000000-0000-4000-8000-000000000002', 'claude', '7c6dfd4f-10b4-51bd-9313-a6aa72f984c8', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '072e3069-a61c-5bc2-9567-dd614b20f742', 'sessions_http_admission_get_sessions_none/second', '21000000-0000-4000-8000-000000000002', 'claude', '7c6dfd4f-10b4-51bd-9313-a6aa72f984c8', 'active', 2, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:01:00+00:00', '2026-01-01T00:01:00+00:00';
