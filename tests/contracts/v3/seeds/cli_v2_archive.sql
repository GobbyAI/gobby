-- The archive case's own seeded project (its id is the case's fixed project id) holds the plan
-- file its git seed wrote, at the checkout the isolated daemon's machine registered for it. The
-- sandboxed CLI runs as that machine, so it resolves the same checkout. One active synthetic
-- strategy plan names the file.
DELETE FROM plans WHERE project_id = 'd6ae07f6-dc69-520a-91a7-a2e83604a9ed';
INSERT INTO plans (id, project_id, plan_id, plan_path, plan_hash, plan_kind, state, root_task_ref, created_at, updated_at, archived_at)
VALUES
  ('c2000000-0000-4000-8000-0000000000a3', 'd6ae07f6-dc69-520a-91a7-a2e83604a9ed', 'cli-v2-archive', '.gobby/plans/cli-v2-archive.md', NULL, 'strategy', 'active', '1', '2026-01-08T00:00:00Z', '2026-01-08T00:00:00Z', NULL);
