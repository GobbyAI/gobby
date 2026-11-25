-- One open task in the case project with an artifact row holding a plan file, a target branch and
-- one expansion attempt.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6ad1', '7b387ac7-8bf4-5b01-aaa5-6d85e282382e', 'Synthetic planned task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO task_artifacts (task_id, plan_file_path, target_branch, expansion_attempts, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6ad1', 'docs/plans/synthetic-plan.md', 'trunk', 1, '2026-01-01T00:00:00Z');
