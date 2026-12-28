SET LOCAL lock_timeout = '2s';

ALTER TABLE sessions ADD COLUMN pending_session_end jsonb;

-- Invalidate the end in the same transaction that changes the session's owner.
-- Keep its spool key until the inbox has archived the superseded delivery.
CREATE FUNCTION supersede_pending_session_end() RETURNS trigger
LANGUAGE plpgsql AS $function$
DECLARE
    keys jsonb;
BEGIN
    IF OLD.pending_session_end IS NOT NULL AND (
        (OLD.status = 'expired'
            AND NEW.status IS DISTINCT FROM 'expired'
            AND NEW.status IS DISTINCT FROM 'deleted')
        OR NEW.machine_id IS DISTINCT FROM OLD.machine_id
        OR NEW.project_id IS DISTINCT FROM OLD.project_id
        OR NEW.agent_run_id IS DISTINCT FROM OLD.agent_run_id
    ) THEN
        keys := COALESCE(OLD.pending_session_end -> 'superseded_keys', '[]'::jsonb);
        IF jsonb_typeof(OLD.pending_session_end -> 'spool_key') = 'string' THEN
            keys := keys || jsonb_build_array(OLD.pending_session_end -> 'spool_key');
        END IF;
        NEW.pending_session_end := CASE WHEN keys = '[]'::jsonb THEN NULL
            ELSE jsonb_build_object('superseded_keys', keys) END;
    END IF;
    RETURN NEW;
END;
$function$;

CREATE TRIGGER trg_sessions_supersede_pending_end
BEFORE UPDATE OF status, machine_id, project_id, agent_run_id ON sessions
FOR EACH ROW EXECUTE FUNCTION supersede_pending_session_end();
