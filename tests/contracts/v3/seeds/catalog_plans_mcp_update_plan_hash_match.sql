-- Root tasks in the case project.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('f5ddae29-c66c-5965-8dde-fdd02634b219', 'f80ecda7-eee7-5809-adb3-9ffcd148423c', 'Synthetic plan root', 2, 'epic', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
-- Registered plan rows of the case project.
INSERT INTO plans (id, project_id, plan_id, plan_path, plan_hash, plan_kind, state, root_task_ref, created_at, updated_at, archived_at) VALUES ('a3b2c66c-ca67-5e9f-9f96-15e8bd3c0c2b', 'f80ecda7-eee7-5809-adb3-9ffcd148423c', 'task-1-synthetic', '.gobby/plans/task-1-synthetic.md', '8c1ce5e3939dda7c136a010f670b2ee8b60f995b7ccdf737a337e6d844166ff1', 'implementation', 'active', '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', NULL);
