-- Tasks of the case project.
INSERT INTO tasks (id, project_id, parent_task_id, title, description, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at) VALUES ('a19f505c-5517-5ed5-b709-b9f9230cc30e', '72660235-491a-5bdf-988a-5542aa63b328', NULL, 'Synthetic expansion root', NULL, 2, 'epic', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
-- Registered plan rows of the case project.
INSERT INTO plans (id, project_id, plan_id, plan_path, plan_hash, plan_kind, state, root_task_ref, created_at, updated_at, archived_at) VALUES ('e99f3ec1-2f50-5739-b89b-76369176e8f8', '72660235-491a-5bdf-988a-5542aa63b328', 'task-1-synthetic', '.gobby/plans/task-1-synthetic.md', '0000000000000000000000000000000000000000000000000000000000000000', 'implementation', 'active', '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', NULL);
-- The case checkout has an empty code index.
INSERT INTO code_indexed_projects (id) VALUES ('72660235-491a-5bdf-988a-5542aa63b328');
INSERT INTO code_indexed_project_states (machine_id, project_id, root_path, total_files, total_symbols, last_indexed_at, index_duration_ms) SELECT machine_id, project_id, root_path, 0, 0, '2026-01-01T00:00:00Z', 0 FROM project_checkouts WHERE project_id = '72660235-491a-5bdf-988a-5542aa63b328';
