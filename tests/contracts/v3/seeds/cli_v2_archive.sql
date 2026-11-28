-- The archive case's own seeded project (its id is the case's fixed project id) holds the plan
-- file its git seed wrote. The CLI sandbox machine gets that project's checkout at the root the
-- seeding machine registered, and one active synthetic strategy plan names the file. Applied
-- after the task fixture, which removes the sandbox machine's checkouts.
DELETE FROM plans WHERE project_id = 'd6ae07f6-dc69-520a-91a7-a2e83604a9ed';
INSERT INTO machines (id, hostname, owner_user_id)
SELECT '5a4db0c5-0000-4000-8000-00000000c11a', 'cli-sandbox', owner_user_id
FROM machines WHERE id = '21000000-0000-4000-8000-000000000002'
ON CONFLICT (id) DO NOTHING;
INSERT INTO project_checkouts (machine_id, project_id, root_path)
SELECT '5a4db0c5-0000-4000-8000-00000000c11a', project_id, root_path
FROM project_checkouts
WHERE machine_id = '21000000-0000-4000-8000-000000000002'
  AND project_id = 'd6ae07f6-dc69-520a-91a7-a2e83604a9ed'
ON CONFLICT (machine_id, project_id) DO NOTHING;
INSERT INTO plans (id, project_id, plan_id, plan_path, plan_hash, plan_kind, state, root_task_ref, created_at, updated_at, archived_at)
VALUES
  ('c2000000-0000-4000-8000-0000000000a3', 'd6ae07f6-dc69-520a-91a7-a2e83604a9ed', 'cli-v2-archive', '.gobby/plans/cli-v2-archive.md', NULL, 'strategy', 'active', '1', '2026-01-08T00:00:00Z', '2026-01-08T00:00:00Z', NULL);
