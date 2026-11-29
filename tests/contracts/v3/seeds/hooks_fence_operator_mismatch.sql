-- A live terminal session row for the envelope's external id, owned by pid 1 with no recorded
-- create time, so the operator's hook from another process is a claimant mismatch.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, terminal_context)
VALUES
  ('a3a77b83-f1c8-50d6-8f07-5c8149e9248b', 'hooks_fence_operator_mismatch/ghost', '21000000-0000-4000-8000-000000000002', 'claude', '393d4f12-534a-57dd-b405-5cd37cd5f17f', 'active', 1, '{"parent_pid": 1}');
