-- One task #1 claimed out of band for the seat's fixed session (0ea935fa-...,
-- recorder_v3_seeds.fixed_session_id): the row names the claimant, and no claim_task call was
-- observed, so the seat's session variables do not hold the claim.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, claimed_by_session_id, created_at, updated_at)
VALUES
  ('fe1f5b35-6b94-5c5a-a02c-83332cbe61f2', '7da58bc9-ccc4-5ee4-93b3-eb09c860804f', 'Synthetic claimed task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '0ea935fa-be72-50d5-812f-284be2d0664e', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
