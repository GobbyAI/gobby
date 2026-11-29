-- Synthetic rows of one case, with fixed ids.
INSERT INTO workspaces (id, machine_id, ref, name, created_at, updated_at)
VALUES ('5b17c525-b848-59d4-8534-bafbedd8f929', '21000000-0000-4000-8000-000000000002', 1028, 'gap-1028', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator, locator_key, host_epoch, title, rows, cols, project_id, attempt_started_at, created_at, updated_at)
VALUES ('c76040be-2b58-5cfc-b813-33046c2c9329', 'native', 'gobby', 'live', 'synthetic-spawn-c76040be-2b58-5cfc-b813-33046c2c9329', '21000000-0000-4000-8000-000000000002', '{"host_terminal_id": "synthetic-host-c76040be-2b58-5cfc-b813-33046c2c9329"}', 'synthetic-host-c76040be-2b58-5cfc-b813-33046c2c9329', 'synthetic-stale-epoch', NULL, 24, 80, 'dadd066a-fe66-592a-a484-e04d09c9a765', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout, created_at, updated_at)
VALUES ('8f03ab52-7a96-56cb-942e-0e8d9e0841bc', '5b17c525-b848-59d4-8534-bafbedd8f929', 0, 'tab-0', 'dadd066a-fe66-592a-a484-e04d09c9a765', 0, '{"kind": "pane", "pane_id": "fc071865-e3f1-59af-afc8-a7ffd1797043"}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('fc071865-e3f1-59af-afc8-a7ffd1797043', '8f03ab52-7a96-56cb-942e-0e8d9e0841bc', 0, 'c76040be-2b58-5cfc-b813-33046c2c9329', false, 'p0', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
