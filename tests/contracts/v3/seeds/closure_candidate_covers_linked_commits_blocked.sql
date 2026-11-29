-- An open task carrying the candidate_covers_linked_commits label that links the trunk
-- advance of the diverged history; the close passes the candidate commit, which does not
-- contain that advance.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, commits, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0084', 'ee4f83be-0eab-510e-bf77-00d716aa8ca9', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-candidate_covers_linked_commits"]', '["527d658c5b45"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
