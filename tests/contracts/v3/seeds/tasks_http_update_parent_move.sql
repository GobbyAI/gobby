-- An old parent with two open children (one of them with a grandchild) and a new parent; the
-- update moves the child with the grandchild, so both paths are rewritten, and the other child is
-- still open under the old parent after the move.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b0301', 'c39668d7-d26a-5669-8533-1776a692e52f', 'Synthetic old parent', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b0302', 'c39668d7-d26a-5669-8533-1776a692e52f', 'Synthetic moved child', 2, 'task', 'pending', 'docs', 0, 2, '1.2', '08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b0301', '[]', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z'),
  ('08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b0303', 'c39668d7-d26a-5669-8533-1776a692e52f', 'Synthetic staying sibling', 2, 'task', 'pending', 'docs', 0, 3, '1.3', '08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b0301', '[]', '2026-01-03T00:00:00Z', '2026-01-03T00:00:00Z'),
  ('08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b0304', 'c39668d7-d26a-5669-8533-1776a692e52f', 'Synthetic carried grandchild', 2, 'task', 'pending', 'docs', 0, 4, '1.2.4', '08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b0302', '[]', '2026-01-04T00:00:00Z', '2026-01-04T00:00:00Z'),
  ('08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b0305', 'c39668d7-d26a-5669-8533-1776a692e52f', 'Synthetic new parent', 2, 'task', 'pending', 'docs', 0, 5, '5', NULL, '[]', '2026-01-05T00:00:00Z', '2026-01-05T00:00:00Z');
