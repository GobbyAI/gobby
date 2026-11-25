-- One open code task in the case project carrying the integration_base label and linking
-- the candidate commit of the candidate history; trunk still sits at the base commit.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, commits, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0017', '7d5bdd91-0ac9-57fb-a621-e7d0067e7ba7', 'Synthetic landing vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-integration_base"]', '["427e27558468"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
