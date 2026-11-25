-- One open, unclaimed task in the case project, and a trigger that refuses any status update of the
-- seeded claimer's own session, so the activity confirmation before the claim fails in the
-- database. The session stays active and its credential still authenticates; only this case's
-- session matches the trigger.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5d81', 'e214ec0a-fb89-5465-b9f8-790d17b7fb1e', 'Synthetic unclaimed task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
CREATE FUNCTION synthetic_refuse_status_update() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  RAISE EXCEPTION 'synthetic status update refusal';
END
$$;
CREATE TRIGGER synthetic_refuse_status_update
  BEFORE UPDATE OF status ON sessions
  FOR EACH ROW
  WHEN (OLD.external_id = 'tasks_mcp_claim_task_session_inactive/claimer')
  EXECUTE FUNCTION synthetic_refuse_status_update();
