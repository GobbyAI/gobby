-- One open code task in the case project carrying the integration_path_grant label and linking
-- the candidate commit of the candidate history; its synthetic/change.txt lies inside the seat's grant.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, commits, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0021', 'f8cf23c2-c30d-5bad-8b1e-99b1c1803db4', 'Synthetic landing vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-integration_path_grant"]', '["427e27558468"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
