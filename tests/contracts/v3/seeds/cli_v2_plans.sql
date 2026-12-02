-- Two synthetic strategy plans in the cli_v2 family project, after the task fixture: one active
-- whose plan file is absent (archiving it moves nothing), and one already archived.
INSERT INTO plans (id, project_id, plan_id, plan_path, plan_hash, plan_kind, state, root_task_ref, created_at, updated_at, archived_at)
VALUES
  ('c2000000-0000-4000-8000-0000000000a1', '00000000-0000-0000-0000-000000000e2e', 'cli-v2-strategy', '.gobby/plans/cli-v2-strategy.md', NULL, 'strategy', 'active', '1', '2026-01-08T00:00:00Z', '2026-01-08T00:00:00Z', NULL),
  ('c2000000-0000-4000-8000-0000000000a2', '00000000-0000-0000-0000-000000000e2e', 'cli-v2-archived', '.gobby/plans/completed/cli-v2-archived.md', NULL, 'strategy', 'archived', '1', '2026-01-09T00:00:00Z', '2026-01-10T00:00:00Z', '2026-01-10T00:00:00Z');
