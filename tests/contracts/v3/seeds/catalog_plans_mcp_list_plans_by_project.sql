-- Root tasks in the case project.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('8629cfef-ee10-5d70-9fda-eea31e8270a2', '90c0a2b7-f8ef-584b-a6fa-0e406cc0584b', 'Synthetic plan root', 2, 'epic', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('dba8924b-c9c3-5fdf-827d-b0d35d6e1a8f', '90c0a2b7-f8ef-584b-a6fa-0e406cc0584b', 'Synthetic archived root', 2, 'epic', 'pending', 'code', 0, 2, '2', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
-- Registered plan rows of the case project.
INSERT INTO plans (id, project_id, plan_id, plan_path, plan_hash, plan_kind, state, root_task_ref, created_at, updated_at, archived_at) VALUES ('9ad558bf-21a7-54ea-ade5-6565f49440bd', '90c0a2b7-f8ef-584b-a6fa-0e406cc0584b', 'task-1-synthetic', '.gobby/plans/task-1-synthetic.md', '0000000000000000000000000000000000000000000000000000000000000000', 'implementation', 'active', '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', NULL);
INSERT INTO plans (id, project_id, plan_id, plan_path, plan_hash, plan_kind, state, root_task_ref, created_at, updated_at, archived_at) VALUES ('f8cf6c93-50de-5602-af77-b2abd4c5e73b', '90c0a2b7-f8ef-584b-a6fa-0e406cc0584b', 'task-2-synthetic-archived', '.gobby/plans/task-2-synthetic-archived.md', '0000000000000000000000000000000000000000000000000000000000000000', 'implementation', 'active', '2', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', NULL);
