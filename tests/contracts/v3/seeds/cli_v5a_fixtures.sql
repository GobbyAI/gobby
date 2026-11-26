-- The cli_v5a fixture rows, all with fixed ids: a project, an active session in it (the variables
-- cases name it), a system-managed cron row of the handler kind (the park, wake, toggle and runs
-- cases name it) and a finished pipeline execution in the family project (the history, search
-- and runs cases name it). Every insert skips a row that exists, so each case that names this
-- seed applies it again without effect.
INSERT INTO projects (id, name)
VALUES ('c5a00000-0000-4000-8000-000000000001', 'cli-v5a-project')
ON CONFLICT (id) DO NOTHING;
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
VALUES ('c5a00000-0000-4000-8000-000000000002', 'cli-v5a-session', '21000000-0000-4000-8000-000000000002', 'claude', 'c5a00000-0000-4000-8000-000000000001', 'active', 1)
ON CONFLICT (id) DO NOTHING;
INSERT INTO cron_jobs (id, project_id, name, schedule_type, interval_seconds, timezone, action_type, action_config, enabled, is_system, next_run_at, created_at, updated_at)
VALUES ('c5a00000-0000-4000-8000-000000000003', 'c5a00000-0000-4000-8000-000000000001', 'cli-v5a-system', 'interval', 86400, 'UTC', 'handler', '{"handler": "cli-v5a-absent"}', TRUE, TRUE, '2099-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')
ON CONFLICT (id) DO NOTHING;
INSERT INTO pipeline_executions (id, pipeline_name, project_id, status, created_at, updated_at)
VALUES ('c5a00000-0000-4000-8000-000000000004', 'cli-v5a-seeded', '00000000-0000-0000-0000-000000000e2e', 'completed', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')
ON CONFLICT (id) DO NOTHING;
