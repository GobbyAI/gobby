-- Synthetic rows of one case, with fixed ids.
INSERT INTO workspaces (id, machine_id, ref, name, created_at, updated_at)
VALUES ('e04c9326-cbc3-55e2-8f5f-b9223bd39394', '21000000-0000-4000-8000-000000000002', 1001, 'gap-1001', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator, locator_key, host_epoch, title, rows, cols, project_id, attempt_started_at, created_at, updated_at)
VALUES ('633fc5d1-0feb-5a3a-a5ef-576e4491a803', 'native', 'gobby', 'live', 'synthetic-spawn-633fc5d1-0feb-5a3a-a5ef-576e4491a803', '21000000-0000-4000-8000-000000000002', '{"host_terminal_id": "synthetic-host-633fc5d1-0feb-5a3a-a5ef-576e4491a803"}', 'synthetic-host-633fc5d1-0feb-5a3a-a5ef-576e4491a803', 'synthetic-stale-epoch', NULL, 24, 80, '3a393784-32a3-5321-bfda-c8e2bf01af3c', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout, created_at, updated_at)
VALUES ('c97dfa1d-69e8-5495-ae97-2f3441f4f7f9', 'e04c9326-cbc3-55e2-8f5f-b9223bd39394', 0, 'tab-0', '3a393784-32a3-5321-bfda-c8e2bf01af3c', 0, '{"kind": "pane", "pane_id": "7ca042f9-c1de-5d7b-b73e-6f44479850ad"}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('7ca042f9-c1de-5d7b-b73e-6f44479850ad', 'c97dfa1d-69e8-5495-ae97-2f3441f4f7f9', 0, '633fc5d1-0feb-5a3a-a5ef-576e4491a803', false, 'p0', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
