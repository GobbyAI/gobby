INSERT INTO tasks (
  id, project_id, title, description, priority, task_type, review_status, category,
  review_fail_count, seq_num, path_cache, parent_task_id, claimed_by_session_id, created_at, updated_at
)
VALUES
  ('f3988fec-8b81-576d-a6a2-9489a14a0001', 'f3988fec-8b81-576d-a6a2-9489a14a5517', 'Synthetic old parent', 'Synthetic description', 2, 'task', 'pending', 'docs', 0,
   1, '1', NULL, NULL,
   '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('f3988fec-8b81-576d-a6a2-9489a14a0002', 'f3988fec-8b81-576d-a6a2-9489a14a5517', 'Synthetic moved branch', 'Synthetic description', 2, 'task', 'pending', 'docs', 0,
   2, '1.2', 'f3988fec-8b81-576d-a6a2-9489a14a0001', NULL,
   '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('f3988fec-8b81-576d-a6a2-9489a14a0003', 'f3988fec-8b81-576d-a6a2-9489a14a5517', 'Synthetic descendant', 'Synthetic description', 2, 'task', 'pending', 'docs', 0,
   3, '1.2.3', 'f3988fec-8b81-576d-a6a2-9489a14a0002', NULL,
   '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('f3988fec-8b81-576d-a6a2-9489a14a0004', 'f3988fec-8b81-576d-a6a2-9489a14a5517', 'Synthetic new parent', 'Synthetic description', 2, 'task', 'pending', 'docs', 0,
   4, '4', NULL, NULL,
   '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('f3988fec-8b81-576d-a6a2-9489a14a0005', 'f3988fec-8b81-576d-a6a2-9489a14a5517', 'Synthetic staying sibling', 'Synthetic description', 2, 'task', 'pending', 'docs', 0,
   5, '1.5', 'f3988fec-8b81-576d-a6a2-9489a14a0001', NULL,
   '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
