-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '6ebeb41b-a62e-5b40-9199-c6bd3729c02b';
-- One active clone row on the case's linked candidate tree.
INSERT INTO clones (id, project_id, machine_id, branch_name, clone_path, base_branch, status, created_at, updated_at) SELECT '320fc0a5-5e65-5936-8b3d-963564be8a42', c.project_id, c.machine_id, 'synthetic-candidate', regexp_replace(c.root_path, '/\.gobby-home/projects/[^/]+$', '') || '/.gobby-home/.gobby/clones/worktrees_admission_delete_source_control_clones_clone_id_agent_token/synthetic-candidate', 'trunk', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z' FROM project_checkouts c WHERE c.project_id = 'baf83a03-569c-5ebc-8d3c-224f423a541d';
