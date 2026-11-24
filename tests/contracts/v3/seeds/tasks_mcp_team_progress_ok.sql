-- The team task of the case project, claimed by the worker seat, is handed to the reviewer seat
-- and then closed, all at fixed 2026-01-01 times, so every span the answer reports is fixed: the
-- claim at 00:00, the hand-off at 00:05 and the close at 00:10.
UPDATE session_tasks SET created_at = '2026-01-01T00:00:00Z'
WHERE task_id IN (SELECT id FROM tasks WHERE project_id = '94292ce3-043f-5196-ab38-7dfb46ee161c');
UPDATE task_lifecycle_events SET created_at = '2026-01-01T00:00:00Z'
WHERE task_id IN (SELECT id FROM tasks WHERE project_id = '94292ce3-043f-5196-ab38-7dfb46ee161c');
INSERT INTO task_lifecycle_events (task_id, from_state, to_state, reason, by_actor, created_at)
SELECT t.id, 'claim:started', 'claim:handed_off',
       'Handed claim from ' || w.id || ' to ' || r.id || ': synthetic hand-off', w.id::text,
       '2026-01-01T00:05:00Z'
FROM tasks t, sessions w, sessions r
WHERE t.project_id = '94292ce3-043f-5196-ab38-7dfb46ee161c' AND t.seq_num = 1
  AND w.external_id = 'tasks_mcp_team_progress_ok/worker'
  AND r.external_id = 'tasks_mcp_team_progress_ok/reviewer';
INSERT INTO task_lifecycle_events (task_id, from_state, to_state, reason, by_actor, created_at)
SELECT t.id, 'claim:handed_off', 'closed', 'Synthetic close', r.id::text, '2026-01-01T00:10:00Z'
FROM tasks t, sessions r
WHERE t.project_id = '94292ce3-043f-5196-ab38-7dfb46ee161c' AND t.seq_num = 1
  AND r.external_id = 'tasks_mcp_team_progress_ok/reviewer';
UPDATE tasks t
SET claimed_by_session_id = r.id, state_bucket = 'closed', closed_reason = 'done',
    closed_at = '2026-01-01T00:10:00Z',
    closed_in_session_id = r.id, updated_at = '2026-01-01T00:10:00Z'
FROM sessions r
WHERE t.project_id = '94292ce3-043f-5196-ab38-7dfb46ee161c' AND t.seq_num = 1
  AND r.external_id = 'tasks_mcp_team_progress_ok/reviewer';
