-- The cli_v5a fixture rows, all with fixed ids. The family shares one daemon, so no case may read
-- a row another case writes: each row a case changes is written by that case alone, and the rows
-- the read cases name are never written.
--
-- - The family project, an active session in it on the isolated daemon's machine, and that
--   session's stored variable (the variables cases name the session; the get case reads the
--   stored variable).
-- - A system-managed cron row of the handler kind in the family project (the list, toggle
--   refusal and runs cases name it; no case writes it).
-- - A second project that holds only the cron rows the cases write, so the list case never sees
--   them: one user row each for the edit, remove, toggle and run cases, one user row the
--   refusal cases name (an edit with no change, a park of a non-system row, an unconfirmed
--   remove), and two system rows: a scheduled one for the park case and a parked one (no next
--   run) for the wake case. The wake row is a one-shot with a fixed future run time, so waking it
--   sets its next run to that fixed time and the case records the change exactly. The add case
--   creates its row in this project too.
-- - A finished pipeline execution in the e2e project (the history, search and runs cases name it).
-- - Two executions of the family's synthetic pipeline, each waiting on one approval step with a
--   fixed token: one for the approve case, one for the reject case.
--
-- Every case that names this seed starts from the same rows, whatever ran before it: each insert
-- restores its row's fixed values, and the cron jobs of both projects (with their runs) and the
-- seeded executions and their steps are removed and written again, so the job the add case
-- created is gone and a job the remove case deleted, or a step the approve or reject case
-- decided, is back as it was.
INSERT INTO projects (id, name)
VALUES ('c5a00000-0000-4000-8000-000000000001', 'cli-v5a-project')
ON CONFLICT (id) DO UPDATE SET name = EXCLUDED.name, deleted_at = NULL;
INSERT INTO projects (id, name)
VALUES ('c5a00000-0000-4000-8000-000000000005', 'cli-v5a-writes')
ON CONFLICT (id) DO UPDATE SET name = EXCLUDED.name, deleted_at = NULL;
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
VALUES ('c5a00000-0000-4000-8000-000000000002', 'cli-v5a-session', '21000000-0000-4000-8000-000000000002', 'claude', 'c5a00000-0000-4000-8000-000000000001', 'active', 1)
ON CONFLICT (id) DO UPDATE SET
  external_id = EXCLUDED.external_id,
  machine_id = EXCLUDED.machine_id,
  source = EXCLUDED.source,
  project_id = EXCLUDED.project_id,
  status = EXCLUDED.status,
  seq_num = EXCLUDED.seq_num;
INSERT INTO session_variables (session_id, variables, updated_at)
VALUES ('c5a00000-0000-4000-8000-000000000002', '{"cli_v5a_flag": true}', '2026-01-01T00:00:00Z')
ON CONFLICT (session_id) DO UPDATE SET
  variables = EXCLUDED.variables,
  updated_at = EXCLUDED.updated_at;
DELETE FROM cron_jobs
WHERE project_id IN ('c5a00000-0000-4000-8000-000000000001', 'c5a00000-0000-4000-8000-000000000005');
INSERT INTO cron_jobs (id, project_id, name, schedule_type, interval_seconds, timezone, action_type, action_config, enabled, is_system, next_run_at, created_at, updated_at)
VALUES
  ('c5a00000-0000-4000-8000-000000000003', 'c5a00000-0000-4000-8000-000000000001', 'cli-v5a-system', 'interval', 86400, 'UTC', 'handler', '{"handler": "cli-v5a-absent"}', TRUE, TRUE, '2099-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c5a00000-0000-4000-8000-000000000006', 'c5a00000-0000-4000-8000-000000000005', 'cli-v5a-edit', 'interval', 86400, 'UTC', 'handler', '{"handler": "cli-v5a-absent"}', TRUE, FALSE, '2099-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c5a00000-0000-4000-8000-000000000007', 'c5a00000-0000-4000-8000-000000000005', 'cli-v5a-remove', 'interval', 86400, 'UTC', 'handler', '{"handler": "cli-v5a-absent"}', TRUE, FALSE, '2099-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c5a00000-0000-4000-8000-000000000008', 'c5a00000-0000-4000-8000-000000000005', 'cli-v5a-toggle', 'interval', 86400, 'UTC', 'handler', '{"handler": "cli-v5a-absent"}', TRUE, FALSE, '2099-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c5a00000-0000-4000-8000-000000000009', 'c5a00000-0000-4000-8000-000000000005', 'cli-v5a-run', 'interval', 86400, 'UTC', 'handler', '{"handler": "cli-v5a-absent"}', TRUE, FALSE, '2099-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c5a00000-0000-4000-8000-00000000000a', 'c5a00000-0000-4000-8000-000000000005', 'cli-v5a-user', 'interval', 86400, 'UTC', 'handler', '{"handler": "cli-v5a-absent"}', TRUE, FALSE, '2099-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c5a00000-0000-4000-8000-00000000000d', 'c5a00000-0000-4000-8000-000000000005', 'cli-v5a-park', 'interval', 86400, 'UTC', 'handler', '{"handler": "cli-v5a-absent"}', TRUE, TRUE, '2099-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO cron_jobs (id, project_id, name, schedule_type, run_at, timezone, action_type, action_config, enabled, is_system, next_run_at, created_at, updated_at)
VALUES
  ('c5a00000-0000-4000-8000-00000000000e', 'c5a00000-0000-4000-8000-000000000005', 'cli-v5a-wake', 'once', '2099-01-01T00:00:00Z', 'UTC', 'handler', '{"handler": "cli-v5a-absent"}', TRUE, TRUE, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
DELETE FROM step_executions
WHERE execution_id IN ('c5a00000-0000-4000-8000-000000000004', 'c5a00000-0000-4000-8000-00000000000b', 'c5a00000-0000-4000-8000-00000000000c');
DELETE FROM pipeline_executions
WHERE id IN ('c5a00000-0000-4000-8000-000000000004', 'c5a00000-0000-4000-8000-00000000000b', 'c5a00000-0000-4000-8000-00000000000c');
INSERT INTO pipeline_executions (id, pipeline_name, project_id, status, created_at, updated_at)
VALUES
  ('c5a00000-0000-4000-8000-000000000004', 'cli-v5a-seeded', '00000000-0000-0000-0000-000000000e2e', 'completed', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c5a00000-0000-4000-8000-00000000000b', 'cli-v5a-pipeline', '00000000-0000-0000-0000-000000000e2e', 'waiting_approval', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c5a00000-0000-4000-8000-00000000000c', 'cli-v5a-pipeline', '00000000-0000-0000-0000-000000000e2e', 'waiting_approval', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO step_executions (execution_id, step_id, status, approval_token)
VALUES
  ('c5a00000-0000-4000-8000-00000000000b', 'skipped', 'waiting_approval', 'cli-v5a-approve-token'),
  ('c5a00000-0000-4000-8000-00000000000c', 'skipped', 'waiting_approval', 'cli-v5a-reject-token');
