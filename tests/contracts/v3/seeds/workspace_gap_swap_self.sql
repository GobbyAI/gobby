-- Synthetic rows of one case, with fixed ids.
INSERT INTO workspaces (id, machine_id, ref, name, created_at, updated_at)
VALUES ('edc5d0f2-c7e8-5c13-a438-c94b7c823c3f', '21000000-0000-4000-8000-000000000002', 1024, 'gap-1024', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator, locator_key, host_epoch, title, rows, cols, project_id, attempt_started_at, created_at, updated_at)
VALUES ('df3f3f8e-dc2a-58ce-a32c-ae74493c2ad4', 'native', 'gobby', 'live', 'synthetic-spawn-df3f3f8e-dc2a-58ce-a32c-ae74493c2ad4', '21000000-0000-4000-8000-000000000002', '{"host_terminal_id": "synthetic-host-df3f3f8e-dc2a-58ce-a32c-ae74493c2ad4"}', 'synthetic-host-df3f3f8e-dc2a-58ce-a32c-ae74493c2ad4', 'synthetic-stale-epoch', NULL, 24, 80, '9f6c0f46-58d0-5358-b7b0-719a2fb6154f', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout, created_at, updated_at)
VALUES ('49c4087c-4865-5f86-9f40-b34fa540fdf0', 'edc5d0f2-c7e8-5c13-a438-c94b7c823c3f', 0, 'tab-0', '9f6c0f46-58d0-5358-b7b0-719a2fb6154f', 0, '{"kind": "pane", "pane_id": "0f7f284c-e453-5308-92a0-2b067a518757"}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('0f7f284c-e453-5308-92a0-2b067a518757', '49c4087c-4865-5f86-9f40-b34fa540fdf0', 0, 'df3f3f8e-dc2a-58ce-a32c-ae74493c2ad4', false, 'p0', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
