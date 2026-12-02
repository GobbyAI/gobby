-- Root tasks in the case project.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('525a802d-b15a-5811-a5b8-e99ecf253f45', '7bc05715-88b5-5623-8d0a-7384f41f450c', 'Synthetic plan root', 2, 'epic', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('58fb909a-a3c4-5899-92cd-7e3a381a5484', '7bc05715-88b5-5623-8d0a-7384f41f450c', 'Synthetic other root', 2, 'epic', 'pending', 'code', 0, 2, '2', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
-- Registered plan rows of the case project.
INSERT INTO plans (id, project_id, plan_id, plan_path, plan_hash, plan_kind, state, root_task_ref, created_at, updated_at, archived_at) VALUES ('12170958-a8e2-5e93-90eb-ab90c25bcb63', '7bc05715-88b5-5623-8d0a-7384f41f450c', 'task-1-synthetic', '.gobby/plans/task-1-synthetic.md', '0000000000000000000000000000000000000000000000000000000000000000', 'implementation', 'active', '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', NULL);
