-- One local session moved to a project that does not exist.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '4627cda2-31d8-57f0-8c1d-649ee34154ec', 'sessions_http_bulk_move_unknown_target/subject', '21000000-0000-4000-8000-000000000002', 'claude', '9ef7315d-dbfa-574f-9bdb-612a5d2d3810', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
