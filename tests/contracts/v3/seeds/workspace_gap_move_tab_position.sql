-- Synthetic rows of one case, with fixed ids.
INSERT INTO workspaces (id, machine_id, ref, name, created_at, updated_at)
VALUES ('caba9341-e29e-53f4-85f6-00c3819a68e4', '21000000-0000-4000-8000-000000000002', 1015, 'gap-1015', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator, locator_key, host_epoch, title, rows, cols, project_id, attempt_started_at, created_at, updated_at)
VALUES ('683f6c18-c4d9-55af-90ce-29337de4078e', 'native', 'gobby', 'live', 'synthetic-spawn-683f6c18-c4d9-55af-90ce-29337de4078e', '21000000-0000-4000-8000-000000000002', '{"host_terminal_id": "synthetic-host-683f6c18-c4d9-55af-90ce-29337de4078e"}', 'synthetic-host-683f6c18-c4d9-55af-90ce-29337de4078e', 'synthetic-stale-epoch', NULL, 24, 80, 'cfd2e3c8-0026-586d-82db-c819a04dc5dc', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout, created_at, updated_at)
VALUES ('a6e172a3-40f0-53e7-8e8b-9eabf7d6d113', 'caba9341-e29e-53f4-85f6-00c3819a68e4', 0, 'tab-0', 'cfd2e3c8-0026-586d-82db-c819a04dc5dc', 0, '{"kind": "pane", "pane_id": "43f70398-c278-5728-b1ed-cef974f56c5d"}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('43f70398-c278-5728-b1ed-cef974f56c5d', 'a6e172a3-40f0-53e7-8e8b-9eabf7d6d113', 0, '683f6c18-c4d9-55af-90ce-29337de4078e', false, 'p0', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator, locator_key, host_epoch, title, rows, cols, project_id, attempt_started_at, created_at, updated_at)
VALUES ('05336c54-2c04-5602-bb01-bede2901789e', 'native', 'gobby', 'live', 'synthetic-spawn-05336c54-2c04-5602-bb01-bede2901789e', '21000000-0000-4000-8000-000000000002', '{"host_terminal_id": "synthetic-host-05336c54-2c04-5602-bb01-bede2901789e"}', 'synthetic-host-05336c54-2c04-5602-bb01-bede2901789e', 'synthetic-stale-epoch', NULL, 24, 80, 'cfd2e3c8-0026-586d-82db-c819a04dc5dc', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout, created_at, updated_at)
VALUES ('b5f92571-c5fb-5f54-a120-5379408481cf', 'caba9341-e29e-53f4-85f6-00c3819a68e4', 1, 'tab-1', 'cfd2e3c8-0026-586d-82db-c819a04dc5dc', 1, '{"kind": "pane", "pane_id": "5bc4803e-df67-5839-a8a7-6dd84b06ceb2"}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('5bc4803e-df67-5839-a8a7-6dd84b06ceb2', 'b5f92571-c5fb-5f54-a120-5379408481cf', 0, '05336c54-2c04-5602-bb01-bede2901789e', false, 'p1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
