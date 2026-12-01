-- One open, unclaimed task in the case project, and a trigger that refuses every new
-- inter-session message, so the claim's assignment notification fails after the claim commits.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b4e41', '0765c517-1725-5910-8464-b79ba5de0575', 'Synthetic notified claim task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
CREATE FUNCTION synthetic_refuse_message() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  RAISE EXCEPTION 'synthetic notification refused';
END
$$;
CREATE TRIGGER synthetic_refuse_message BEFORE INSERT ON inter_session_messages
  FOR EACH ROW EXECUTE FUNCTION synthetic_refuse_message();
