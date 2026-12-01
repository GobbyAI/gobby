-- Synthetic rows of one case, with fixed ids.
INSERT INTO workspaces (id, machine_id, ref, name, created_at, updated_at)
VALUES ('7172a9ad-a510-51d5-a35d-6cf856d5bfa3', '21000000-0000-4000-8000-000000000002', 1030, 'gap-1030', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator, locator_key, host_epoch, title, rows, cols, project_id, attempt_started_at, created_at, updated_at)
VALUES ('aceef782-e349-5908-8a1a-a26db322a8f5', 'native', 'gobby', 'live', 'synthetic-spawn-aceef782-e349-5908-8a1a-a26db322a8f5', '21000000-0000-4000-8000-000000000002', '{"host_terminal_id": "synthetic-host-aceef782-e349-5908-8a1a-a26db322a8f5"}', 'synthetic-host-aceef782-e349-5908-8a1a-a26db322a8f5', 'synthetic-stale-epoch', NULL, 24, 80, 'd4ffc7a8-76ea-562f-988a-94a9b038f4da', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout, created_at, updated_at)
VALUES ('e0b8640d-c553-5b2c-a0b6-ce3facb82154', '7172a9ad-a510-51d5-a35d-6cf856d5bfa3', 0, 'tab-0', 'd4ffc7a8-76ea-562f-988a-94a9b038f4da', 0, '{"kind": "pane", "pane_id": "30e29de2-91a0-54b3-a812-e7b50ea3d742"}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('30e29de2-91a0-54b3-a812-e7b50ea3d742', 'e0b8640d-c553-5b2c-a0b6-ce3facb82154', 0, 'aceef782-e349-5908-8a1a-a26db322a8f5', false, 'p0', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
