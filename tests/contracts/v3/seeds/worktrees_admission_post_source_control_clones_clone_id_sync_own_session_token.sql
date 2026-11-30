-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '12d760df-41e4-5f6a-ac5f-4dd442fd65a8';
-- One active clone row on the case's linked candidate tree; the checkout's
-- origin remote is the repository itself, tracked by the candidate branch.
INSERT INTO clones (id, project_id, machine_id, branch_name, clone_path, base_branch, status, created_at, updated_at) SELECT 'e56a53ca-579e-5970-a3fd-d0ec8d47020a', c.project_id, c.machine_id, 'synthetic-candidate', regexp_replace(c.root_path, '/\.gobby-home/projects/[^/]+$', '') || '/.gobby-home/.gobby/clones/worktrees_admission_post_source_control_clones_clone_id_sync_own_session_token/synthetic-candidate', 'trunk', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z' FROM project_checkouts c WHERE c.project_id = 'eb9afcc3-3352-548e-a0ee-e0891b1965a6';
