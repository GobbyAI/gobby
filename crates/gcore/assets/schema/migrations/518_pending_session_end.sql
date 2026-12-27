SET LOCAL lock_timeout = '2s';

ALTER TABLE sessions ADD COLUMN pending_session_end jsonb;

-- Invalidate the end in the same transaction that changes the session's owner.
-- Keep its spool key until the inbox has archived the superseded delivery.
CREATE FUNCTION supersede_pending_session_end() RETURNS trigger
LANGUAGE plpgsql AS $function$
BEGIN
    IF OLD.pending_session_end ? 'spool_key' AND (
        (OLD.status = 'expired' AND NEW.status IN (
            'active', 'awaiting_approval', 'awaiting_handoff', 'awaiting_input',
            'idle', 'interrupted', 'paused', 'waiting'
        ))
        OR NEW.machine_id IS DISTINCT FROM OLD.machine_id
        OR NEW.project_id IS DISTINCT FROM OLD.project_id
        OR NEW.agent_run_id IS DISTINCT FROM OLD.agent_run_id
    ) THEN
        NEW.pending_session_end := jsonb_build_object(
            'superseded_keys',
            COALESCE(OLD.pending_session_end -> 'superseded_keys', '[]'::jsonb)
                || jsonb_build_array(OLD.pending_session_end -> 'spool_key')
        );
    END IF;
    RETURN NEW;
END;
$function$;

CREATE TRIGGER trg_sessions_supersede_pending_end
BEFORE UPDATE OF status, machine_id, project_id, agent_run_id ON sessions
FOR EACH ROW EXECUTE FUNCTION supersede_pending_session_end();

RESET lock_timeout;
