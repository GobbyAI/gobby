-- A second project with no checkout on this machine.
INSERT INTO projects (id, name, created_at, updated_at) VALUES ('48b97e47-2df6-5fbd-bc7c-f0de5a55d957', 'synthetic-unchecked', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
-- Tasks of the case project.
INSERT INTO tasks (id, project_id, parent_task_id, title, description, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at) VALUES ('43a4947c-3958-59b2-9549-468523ad74eb', '48b97e47-2df6-5fbd-bc7c-f0de5a55d957', NULL, 'Synthetic expansion root', NULL, 2, 'epic', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
-- Registered plan rows of the case project.
INSERT INTO plans (id, project_id, plan_id, plan_path, plan_hash, plan_kind, state, root_task_ref, created_at, updated_at, archived_at) VALUES ('c60e1e38-7e62-5971-816e-a0fbf0df7830', '48b97e47-2df6-5fbd-bc7c-f0de5a55d957', 'task-1-synthetic', '.gobby/plans/task-1-synthetic.md', '0000000000000000000000000000000000000000000000000000000000000000', 'implementation', 'active', '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', NULL);
