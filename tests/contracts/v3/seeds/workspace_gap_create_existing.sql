-- Synthetic rows of one case, with fixed ids.
INSERT INTO workspaces (id, machine_id, ref, name, created_at, updated_at)
VALUES ('44554a75-7f85-59a4-aac0-fa615f9d7a95', '21000000-0000-4000-8000-000000000002', 1008, 'gap-existing', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator, locator_key, host_epoch, title, rows, cols, project_id, attempt_started_at, created_at, updated_at)
VALUES ('e9790637-9455-5c2e-aec5-7f751dff0c6a', 'native', 'gobby', 'live', 'synthetic-spawn-e9790637-9455-5c2e-aec5-7f751dff0c6a', '21000000-0000-4000-8000-000000000002', '{"host_terminal_id": "synthetic-host-e9790637-9455-5c2e-aec5-7f751dff0c6a"}', 'synthetic-host-e9790637-9455-5c2e-aec5-7f751dff0c6a', 'synthetic-stale-epoch', NULL, 24, 80, '86a86f56-fddb-53c1-839e-f5958b988a20', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout, created_at, updated_at)
VALUES ('f708f0d9-c032-5aa7-a569-be6ffb2e4b39', '44554a75-7f85-59a4-aac0-fa615f9d7a95', 0, 'tab-0', '86a86f56-fddb-53c1-839e-f5958b988a20', 0, '{"kind": "pane", "pane_id": "51bd5d11-4266-5dd7-8a6c-28fc00354455"}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('51bd5d11-4266-5dd7-8a6c-28fc00354455', 'f708f0d9-c032-5aa7-a569-be6ffb2e4b39', 0, 'e9790637-9455-5c2e-aec5-7f751dff0c6a', false, 'p0', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
