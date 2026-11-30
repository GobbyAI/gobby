-- Two sessions in the case project, listed by project.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '8268c341-4cc1-5a70-9c8f-a1a2af9ed28c', 'sessions_http_list_project/first', '21000000-0000-4000-8000-000000000002', 'claude', 'a0da3e56-9733-51c2-a412-d64d28787eec', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '9fc6f9c5-8dff-5777-8ba0-05f800f19c12', 'sessions_http_list_project/second', '21000000-0000-4000-8000-000000000002', 'claude', 'a0da3e56-9733-51c2-a412-d64d28787eec', 'active', 2, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:01:00+00:00', '2026-01-01T00:01:00+00:00';
