-- The CLI sandbox machine (the fixed machine id every CLI case runs as) gets a checkout of the
-- cli_v2 family project at the root the daemon's machine has registered, so a CLI verb that
-- resolves the project root through its own machine finds the family project directory.
-- Applied after the task fixture, which removes it again for the next case.
INSERT INTO machines (id, hostname, owner_user_id)
SELECT '5a4db0c5-0000-4000-8000-00000000c11a', 'cli-sandbox', owner_user_id
FROM machines WHERE id = '21000000-0000-4000-8000-000000000002'
ON CONFLICT (id) DO NOTHING;
INSERT INTO project_checkouts (machine_id, project_id, root_path)
SELECT '5a4db0c5-0000-4000-8000-00000000c11a', project_id, root_path
FROM project_checkouts
WHERE machine_id = '21000000-0000-4000-8000-000000000002'
  AND project_id = '00000000-0000-0000-0000-000000000e2e'
ON CONFLICT (machine_id, project_id) DO NOTHING;
