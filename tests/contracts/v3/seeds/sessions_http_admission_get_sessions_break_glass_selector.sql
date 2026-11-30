-- Two sessions in the case project, listed by project.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'a278c991-0623-5937-a91a-7b269476e1c7', 'sessions_http_admission_get_sessions_break_glass_selector/first', '21000000-0000-4000-8000-000000000002', 'claude', 'bc01978d-2490-5629-8fdb-65f46d3d72ba', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'f587962c-0af9-5ed8-bad7-3321f0ecd50b', 'sessions_http_admission_get_sessions_break_glass_selector/second', '21000000-0000-4000-8000-000000000002', 'claude', 'bc01978d-2490-5629-8fdb-65f46d3d72ba', 'active', 2, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:01:00+00:00', '2026-01-01T00:01:00+00:00';
