-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'e151a039-5246-5a56-82fa-c9e649e7f45b';
-- One active clone row on the case's linked candidate tree.
INSERT INTO clones (id, project_id, machine_id, branch_name, clone_path, base_branch, status, created_at, updated_at) SELECT 'b81eec86-77b9-577c-9ba8-98680d1f2f6d', c.project_id, c.machine_id, 'synthetic-candidate', regexp_replace(c.root_path, '/\.gobby-home/projects/[^/]+$', '') || '/.gobby-home/.gobby/clones/worktrees_admission_get_source_control_clones_managed_cookie/synthetic-candidate', 'trunk', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z' FROM project_checkouts c WHERE c.project_id = '2001b85f-c76f-53a9-9a4c-eac8ef4305c0';
