-- One open, escalated, unclaimed task in the case project; the seeded claimer takes it. Its
-- updated_at is the seed's clock reading, inside the run window, so the claim's bump is ranked.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, escalated_at, escalation_reason, is_escalated, created_at, updated_at)
VALUES
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2e0906', '3ae84019-bcea-5c91-a166-828dd3dab1d9', 'Synthetic escalated task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-02T00:00:00Z', 'Synthetic escalation reason.', TRUE, '2026-01-01T00:00:00Z', now());
