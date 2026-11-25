-- Synthetic rows of one case, with fixed ids.
INSERT INTO workspaces (id, machine_id, ref, name, created_at, updated_at)
VALUES ('22591cc9-70f4-56ea-ac19-1c04d31de137', '21000000-0000-4000-8000-000000000002', 1031, 'gap-1031', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator, locator_key, host_epoch, title, rows, cols, project_id, attempt_started_at, created_at, updated_at)
VALUES ('232dd4f8-6b7d-5c6b-94f6-385dc5caa166', 'native', 'gobby', 'live', 'synthetic-spawn-232dd4f8-6b7d-5c6b-94f6-385dc5caa166', '21000000-0000-4000-8000-000000000002', '{"host_terminal_id": "synthetic-host-232dd4f8-6b7d-5c6b-94f6-385dc5caa166"}', 'synthetic-host-232dd4f8-6b7d-5c6b-94f6-385dc5caa166', 'synthetic-stale-epoch', NULL, 24, 80, '2e86df1a-1d6d-52a6-8429-98b25abe1032', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout, created_at, updated_at)
VALUES ('0b4ffd07-03e1-5579-a22a-6cbb4e00b3da', '22591cc9-70f4-56ea-ac19-1c04d31de137', 0, 'tab-0', '2e86df1a-1d6d-52a6-8429-98b25abe1032', 0, '{"kind": "pane", "pane_id": "d694ccbb-3df5-51b0-9ab6-196b9617ab68"}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('d694ccbb-3df5-51b0-9ab6-196b9617ab68', '0b4ffd07-03e1-5579-a22a-6cbb4e00b3da', 0, '232dd4f8-6b7d-5c6b-94f6-385dc5caa166', false, 'p0', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
