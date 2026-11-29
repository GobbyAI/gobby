-- Five tasks in the case project and a sixth that is escalated; listed with state=escalated.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('b3d1e0a7-5c4f-4e2a-9f61-0c7d8e9a0401', '0e5d9b6d-08a2-5663-beee-ca8a193f4691', 'Synthetic alpha epic', 1, 'epic', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-red"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-06T00:00:00Z'),
  ('b3d1e0a7-5c4f-4e2a-9f61-0c7d8e9a0402', '0e5d9b6d-08a2-5663-beee-ca8a193f4691', 'Synthetic beta child', 0, 'feature', 'pending', 'code', 0, 2, '1.2', 'b3d1e0a7-5c4f-4e2a-9f61-0c7d8e9a0401', '["synthetic-blue"]', NULL, NULL, '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z'),
  ('b3d1e0a7-5c4f-4e2a-9f61-0c7d8e9a0403', '0e5d9b6d-08a2-5663-beee-ca8a193f4691', 'Synthetic gamma closed', 2, 'bug', 'pending', 'code', 0, 3, '3', NULL, '["synthetic-red"]', 'done', '2026-01-07T00:00:00Z', '2026-01-03T00:00:00Z', '2026-01-07T00:00:00Z'),
  ('b3d1e0a7-5c4f-4e2a-9f61-0c7d8e9a0404', '0e5d9b6d-08a2-5663-beee-ca8a193f4691', 'Synthetic delta chore', 3, 'chore', 'pending', 'code', 0, 4, '4', NULL, '[]', NULL, NULL, '2026-01-04T00:00:00Z', '2026-01-04T00:00:00Z'),
  ('b3d1e0a7-5c4f-4e2a-9f61-0c7d8e9a0405', '0e5d9b6d-08a2-5663-beee-ca8a193f4691', 'Synthetic epsilon closed', 2, 'task', 'pending', 'code', 0, 5, '5', NULL, '[]', 'done', '2026-01-05T12:00:00Z', '2026-01-05T00:00:00Z', '2026-01-05T12:00:00Z');
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, is_escalated, escalated_at, escalation_reason, created_at, updated_at)
VALUES
  ('b3d1e0a7-5c4f-4e2a-9f61-0c7d8e9a0406', '0e5d9b6d-08a2-5663-beee-ca8a193f4691', 'Synthetic zeta escalated', 2, 'task', 'pending', 'code', 0, 6, '6', TRUE, '2026-01-06T00:00:00Z', 'Synthetic escalation reason', '2026-01-06T00:00:00Z', '2026-01-06T00:00:00Z');
