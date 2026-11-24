-- One open, unclaimed task in the case project; the revoked session cookie must not claim it for the
-- seeded session.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000002101', '6178b7fe-811d-5015-acb1-398c0c9270a2', 'Synthetic revoked cookie claimable task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
