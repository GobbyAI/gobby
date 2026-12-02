-- Root tasks in the case project.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('d27a521c-c53c-5247-935e-e2a6719f964e', '2945d338-c4de-5a3b-8861-080fe61c4427', 'Synthetic plan root', 2, 'epic', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
-- Registered plan rows of the case project.
INSERT INTO plans (id, project_id, plan_id, plan_path, plan_hash, plan_kind, state, root_task_ref, created_at, updated_at, archived_at) VALUES ('35e1a274-0354-532d-bb5f-b1afabb7d3a3', '2945d338-c4de-5a3b-8861-080fe61c4427', 'task-1-synthetic', '.gobby/plans/task-1-synthetic.md', '8c1ce5e3939dda7c136a010f670b2ee8b60f995b7ccdf737a337e6d844166ff1', 'implementation', 'active', '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', NULL);
