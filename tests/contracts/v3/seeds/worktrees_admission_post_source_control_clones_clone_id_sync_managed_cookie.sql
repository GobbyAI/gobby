-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '4eeeabad-43bc-5ca5-b3ee-4acba123ca67';
-- One active clone row on the case's linked candidate tree; the checkout's
-- origin remote is the repository itself, tracked by the candidate branch.
INSERT INTO clones (id, project_id, machine_id, branch_name, clone_path, base_branch, status, created_at, updated_at) SELECT '033fc74f-c49f-5e54-8b8a-d4819070bbd9', c.project_id, c.machine_id, 'synthetic-candidate', regexp_replace(c.root_path, '/\.gobby-home/projects/[^/]+$', '') || '/.gobby-home/.gobby/clones/worktrees_admission_post_source_control_clones_clone_id_sync_managed_cookie/synthetic-candidate', 'trunk', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z' FROM project_checkouts c WHERE c.project_id = 'f8dba974-0dcb-503e-a7e0-e9b413ea248d';
