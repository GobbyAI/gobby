-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'ee8fd340-d440-5715-9352-f0a0fa74f11e';
-- Two sessions in the case project, listed by project.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '13af8298-fb52-5a54-a7b8-6dc14eab162b', 'sessions_http_admission_get_sessions_managed_cookie/first', '21000000-0000-4000-8000-000000000002', 'claude', '3e454048-2602-5a7b-9d9a-c07b06182daa', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '999e9ade-d9a6-50eb-9748-8a74c0fcbbbc', 'sessions_http_admission_get_sessions_managed_cookie/second', '21000000-0000-4000-8000-000000000002', 'claude', '3e454048-2602-5a7b-9d9a-c07b06182daa', 'active', 2, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:01:00+00:00', '2026-01-01T00:01:00+00:00';
