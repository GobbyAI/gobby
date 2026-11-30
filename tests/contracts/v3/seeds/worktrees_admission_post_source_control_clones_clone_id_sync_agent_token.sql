-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '02e2f37a-6e7c-5219-87e8-b69ec64313e0';
-- One active clone row on the case's linked candidate tree; the checkout's
-- origin remote is the repository itself, tracked by the candidate branch.
INSERT INTO clones (id, project_id, machine_id, branch_name, clone_path, base_branch, status, created_at, updated_at) SELECT '6134776b-032d-5182-8b78-0ecc6c5c6022', c.project_id, c.machine_id, 'synthetic-candidate', regexp_replace(c.root_path, '/\.gobby-home/projects/[^/]+$', '') || '/.gobby-home/.gobby/clones/worktrees_admission_post_source_control_clones_clone_id_sync_agent_token/synthetic-candidate', 'trunk', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z' FROM project_checkouts c WHERE c.project_id = 'dcf3d893-ae04-5437-9fac-75f0dbe73051';
