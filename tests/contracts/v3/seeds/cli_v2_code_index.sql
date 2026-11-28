-- The plan cwd fixture's project gets an empty code index for the CLI sandbox machine, so plan
-- validation that requires symbol validation finds an index for it. The fixture plan targets a
-- file the index does not hold. Applied after the task fixture, which removes it again.
INSERT INTO machines (id, hostname, owner_user_id)
SELECT '5a4db0c5-0000-4000-8000-00000000c11a', 'cli-sandbox', owner_user_id
FROM machines WHERE id = '21000000-0000-4000-8000-000000000002'
ON CONFLICT (id) DO NOTHING;
INSERT INTO code_indexed_projects (id)
VALUES ('5a4db0c5-0000-4000-8000-00000000c11b')
ON CONFLICT (id) DO NOTHING;
INSERT INTO code_indexed_project_states (machine_id, project_id, root_path, total_files, total_symbols, last_indexed_at)
VALUES ('5a4db0c5-0000-4000-8000-00000000c11a', '5a4db0c5-0000-4000-8000-00000000c11b', 'cli-plan-fixture', 0, 0, '2026-01-01T00:00:00Z')
ON CONFLICT (machine_id, project_id) DO NOTHING;
