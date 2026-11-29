-- One open task with one manual file row; the update sets affected_files to null.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b1101', 'a91d798b-7ea4-50ea-82fa-a7c5512e93ec', 'Synthetic declared scope task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO task_affected_files (task_id, file_path, annotation_source)
VALUES
  ('08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b1101', 'docs/synthetic/declared.md', 'manual');
