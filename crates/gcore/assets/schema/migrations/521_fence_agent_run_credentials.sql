-- #27386: an agent run gets a credential only while it is live, and only under its own ID.
-- The release of a run on a lost machine takes the lock of that one execution, so no other
-- execution may hold a credential of the run. Both functions keep the rest of their bodies
-- (475 and 466).

CREATE OR REPLACE FUNCTION gobby_agent_auth.issue_principal(requested_execution_id uuid, requested_owner_kind text, requested_session_id uuid, requested_agent_run_id uuid, requested_machine_id uuid, requested_expires_at timestamp with time zone, requested_password text, requested_project_path text DEFAULT NULL) RETURNS TABLE(role_name name, credential_generation integer)
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'gobby_agent_auth', 'pg_temp'
    SET createrole_self_grant TO ''
    SET password_encryption TO 'scram-sha-256'
    AS $$
DECLARE
    resolved_project_id UUID;
    resolved_agent_run_id UUID;
    resolved_run_machine_id UUID;
    resolved_run_status TEXT;
    resolved_worktree_id UUID;
    resolved_clone_id UUID;
    resolved_workspace_path TEXT;
    resolved_overlay_project_id UUID;
    derived_role_name NAME;
    binding_id UUID;
    next_generation INTEGER;
    prior_binding principal_bindings%ROWTYPE;
BEGIN
    PERFORM pg_advisory_xact_lock(hashtextextended(requested_execution_id::TEXT, 0));
    IF EXISTS (
        SELECT 1 FROM forced_revocations fr
        WHERE fr.managed_execution_id = requested_execution_id
    ) THEN
        RAISE EXCEPTION 'managed execution access was force-revoked by an operator'
            USING ERRCODE = '42501';
    END IF;
    IF requested_owner_kind NOT IN ('agent_run', 'tool_chat') THEN
        RAISE EXCEPTION 'unsupported managed principal owner kind'
            USING ERRCODE = '22023';
    END IF;
    IF requested_expires_at <= clock_timestamp() THEN
        RAISE EXCEPTION 'managed principal expiry must be in the future'
            USING ERRCODE = '22023';
    END IF;
    IF requested_password IS NULL OR requested_password = '' THEN
        RAISE EXCEPTION 'managed principal password must not be empty'
            USING ERRCODE = '22023';
    END IF;
    SELECT COALESCE(max(pb.credential_generation), 0) + 1 INTO next_generation
    FROM principal_bindings pb WHERE pb.managed_execution_id = requested_execution_id;
    IF next_generation > 1 THEN
        SELECT * INTO STRICT prior_binding FROM principal_bindings pb
        WHERE pb.managed_execution_id = requested_execution_id
        ORDER BY pb.credential_generation DESC LIMIT 1;
        IF requested_owner_kind <> 'agent_run' OR EXISTS (
            SELECT 1 FROM principal_bindings pb
            WHERE pb.managed_execution_id = requested_execution_id
              AND ((pb.revoked_at IS NULL AND pb.revocation_requested_at IS NULL) OR
                   ROW(pb.owner_kind, pb.agent_run_id, pb.session_id, pb.issuing_machine_id,
                       pb.project_id, pb.code_overlay_project_id)
                   IS DISTINCT FROM
                   ROW(requested_owner_kind, requested_agent_run_id, requested_session_id,
                       requested_machine_id, prior_binding.project_id,
                       prior_binding.code_overlay_project_id))
        ) THEN
            RAISE EXCEPTION 'managed execution already has a principal binding'
                USING ERRCODE = '23505';
        END IF;
        -- Revocation history never overrides an ended or changed owner.
        PERFORM 1 FROM public.agent_runs run
        JOIN public.sessions session ON session.id = requested_session_id
        WHERE run.id = requested_agent_run_id AND run.machine_id = requested_machine_id
          AND run.status IN ('queued', 'pending', 'running')
          AND session.agent_run_id = run.id AND session.machine_id = requested_machine_id
          AND session.project_id = prior_binding.project_id
          AND COALESCE(session.status, 'active') NOT IN ('expired', 'deleted');
        IF NOT FOUND THEN
            RAISE EXCEPTION 'managed principal recovery requires the same live owner'
                USING ERRCODE = '42501';
        END IF;
        -- Finish a prior revocation before minting any successor. The execution
        -- lock and identity checks above also cover this retry.
        IF EXISTS (
            SELECT 1 FROM principal_bindings pb
            WHERE pb.managed_execution_id = requested_execution_id
              AND pb.revoked_at IS NULL AND pb.revocation_requested_at IS NOT NULL
        ) THEN
            IF revoke_principal(requested_execution_id, NULL) < 0 THEN
                RAISE EXCEPTION 'managed principal revocation is pending; retry recovery'
                    USING ERRCODE = '55000';
            END IF;
        END IF;
    END IF;

    SELECT project_id, agent_run_id
    INTO resolved_project_id, resolved_agent_run_id
    FROM public.sessions
    WHERE id = requested_session_id;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'managed principal session does not exist'
            USING ERRCODE = '23503';
    END IF;
    IF resolved_agent_run_id IS DISTINCT FROM requested_agent_run_id THEN
        RAISE EXCEPTION 'managed principal agent run does not match its session'
            USING ERRCODE = '23503';
    END IF;
    IF NOT EXISTS (SELECT 1 FROM public.machines WHERE id = requested_machine_id) THEN
        RAISE EXCEPTION 'managed principal issuing machine does not exist'
            USING ERRCODE = '23503';
    END IF;

    IF requested_owner_kind = 'agent_run' THEN
        IF requested_agent_run_id IS NULL THEN
            RAISE EXCEPTION 'agent-run principal requires an agent run'
                USING ERRCODE = '23503';
        END IF;
        SELECT machine_id, worktree_id, clone_id, status
        INTO resolved_run_machine_id, resolved_worktree_id, resolved_clone_id, resolved_run_status
        FROM public.agent_runs
        WHERE id = requested_agent_run_id;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'managed principal agent run does not exist'
                USING ERRCODE = '23503';
        END IF;
        IF resolved_run_machine_id IS DISTINCT FROM requested_machine_id THEN
            RAISE EXCEPTION 'managed principal agent run belongs to another machine'
                USING ERRCODE = '23503';
        END IF;
        IF requested_execution_id <> requested_agent_run_id THEN
            RAISE EXCEPTION 'agent-run principal requires the run as its managed execution'
                USING ERRCODE = '42501';
        END IF;
        IF resolved_run_status IS NULL
           OR resolved_run_status NOT IN ('queued', 'pending', 'running') THEN
            RAISE EXCEPTION 'agent-run principal requires a live agent run'
                USING ERRCODE = '42501';
        END IF;
        IF resolved_worktree_id IS NOT NULL AND resolved_clone_id IS NOT NULL THEN
            RAISE EXCEPTION 'managed principal agent run has multiple isolation workspaces'
                USING ERRCODE = '23514';
        END IF;
        IF resolved_worktree_id IS NOT NULL THEN
            SELECT worktree_path INTO resolved_workspace_path
            FROM public.worktrees
            WHERE id = resolved_worktree_id
              AND project_id = resolved_project_id
              AND machine_id = requested_machine_id;
            IF NOT FOUND THEN
                RAISE EXCEPTION 'managed principal worktree does not match project and machine'
                    USING ERRCODE = '23503';
            END IF;
        ELSIF resolved_clone_id IS NOT NULL THEN
            SELECT clone_path INTO resolved_workspace_path
            FROM public.clones
            WHERE id = resolved_clone_id
              AND project_id = resolved_project_id
              AND machine_id = requested_machine_id;
            IF NOT FOUND THEN
                RAISE EXCEPTION 'managed principal clone does not match project and machine'
                    USING ERRCODE = '23503';
            END IF;
        ELSIF requested_project_path IS NOT NULL THEN
            SELECT worktree_path INTO resolved_workspace_path
            FROM public.worktrees
            WHERE worktree_path = requested_project_path
              AND project_id = resolved_project_id
              AND machine_id = requested_machine_id;
        END IF;
        IF resolved_workspace_path IS NOT NULL THEN
            resolved_overlay_project_id := code_index_project_id(resolved_workspace_path);
        END IF;
    END IF;

    IF next_generation > 1 THEN
        resolved_overlay_project_id := prior_binding.code_overlay_project_id;
    END IF;

    derived_role_name := (
        'gobby_agent_' || replace(requested_execution_id::TEXT, '-', '') || '_' || next_generation
    )::NAME;
    EXECUTE format(
        'CREATE ROLE %I LOGIN PASSWORD %L VALID UNTIL %L INHERIT '
        'NOSUPERUSER NOCREATEROLE NOCREATEDB NOREPLICATION NOBYPASSRLS',
        derived_role_name,
        requested_password,
        requested_expires_at
    );
    EXECUTE format(
        'GRANT %I TO %I WITH ADMIN FALSE, INHERIT TRUE, SET FALSE',
        'gobby_gcode_capability',
        derived_role_name
    );

    INSERT INTO principal_bindings (
        role_name,
        owner_kind,
        managed_execution_id,
        agent_run_id,
        session_id,
        project_id,
        code_overlay_project_id,
        issuing_machine_id,
        expires_at,
        credential_generation
    ) VALUES (
        derived_role_name,
        requested_owner_kind,
        requested_execution_id,
        requested_agent_run_id,
        requested_session_id,
        resolved_project_id,
        resolved_overlay_project_id,
        requested_machine_id,
        requested_expires_at,
        next_generation
    ) RETURNING id INTO binding_id;

    INSERT INTO principal_audit_events (
        binding_id,
        event_type,
        managed_execution_id,
        role_name,
        credential_generation,
        project_id
    ) VALUES (
        binding_id,
        'issue',
        requested_execution_id,
        derived_role_name,
        next_generation,
        resolved_project_id
    );
    RETURN QUERY SELECT derived_role_name, next_generation;
END
$$;

CREATE OR REPLACE FUNCTION gobby_agent_auth.rotate_principal(
    requested_execution_id uuid,
    requested_expires_at timestamp with time zone,
    requested_password text
) RETURNS TABLE(role_name name, credential_generation integer)
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'gobby_agent_auth', 'pg_temp'
    SET createrole_self_grant TO ''
    SET password_encryption TO 'scram-sha-256'
    AS $$
DECLARE
    source_binding principal_bindings%ROWTYPE;
    active_count INTEGER;
    next_generation INTEGER;
    derived_role_name NAME;
    binding_id UUID;
BEGIN
    PERFORM pg_advisory_xact_lock(hashtextextended(requested_execution_id::TEXT, 0));
    IF requested_expires_at <= clock_timestamp() THEN
        RAISE EXCEPTION 'managed principal expiry must be in the future'
            USING ERRCODE = '22023';
    END IF;
    IF requested_password IS NULL OR requested_password = '' THEN
        RAISE EXCEPTION 'managed principal password must not be empty'
            USING ERRCODE = '22023';
    END IF;
    SELECT count(*) INTO active_count
    FROM principal_bindings
    WHERE managed_execution_id = requested_execution_id
      AND revoked_at IS NULL
      AND revocation_requested_at IS NULL;
    IF active_count <> 1 THEN
        RAISE EXCEPTION 'rotation requires exactly one active principal binding'
            USING ERRCODE = '42501';
    END IF;
    SELECT * INTO STRICT source_binding
    FROM principal_bindings
    WHERE managed_execution_id = requested_execution_id
      AND revoked_at IS NULL
      AND revocation_requested_at IS NULL;
    IF source_binding.owner_kind = 'agent_run' AND NOT EXISTS (
        SELECT 1 FROM public.agent_runs run
        WHERE run.id = source_binding.agent_run_id
          AND run.id = requested_execution_id
          AND run.status IN ('queued', 'pending', 'running')
    ) THEN
        RAISE EXCEPTION 'agent-run principal requires a live agent run'
            USING ERRCODE = '42501';
    END IF;
    IF NOT is_current_rotation_binding(requested_execution_id, source_binding.credential_generation)
       OR EXISTS (SELECT 1 FROM principal_bindings pb
                  WHERE pb.managed_execution_id = requested_execution_id AND pb.revoked_at IS NULL
                    AND pb.predecessor_drain_deadline IS NOT NULL) THEN
        RAISE EXCEPTION 'rotation requires one current binding without a draining predecessor'
            USING ERRCODE = '42501';
    END IF;
    SELECT COALESCE(max(pb.credential_generation), 0) + 1
    INTO next_generation
    FROM principal_bindings pb
    WHERE pb.managed_execution_id = requested_execution_id;

    derived_role_name := (
        'gobby_agent_' || replace(requested_execution_id::TEXT, '-', '') || '_' || next_generation
    )::NAME;
    EXECUTE format(
        'CREATE ROLE %I LOGIN PASSWORD %L VALID UNTIL %L INHERIT '
        'NOSUPERUSER NOCREATEROLE NOCREATEDB NOREPLICATION NOBYPASSRLS',
        derived_role_name,
        requested_password,
        requested_expires_at
    );
    EXECUTE format(
        'GRANT %I TO %I WITH ADMIN FALSE, INHERIT TRUE, SET FALSE',
        'gobby_gcode_capability',
        derived_role_name
    );

    INSERT INTO principal_bindings (
        role_name,
        owner_kind,
        managed_execution_id,
        agent_run_id,
        session_id,
        project_id,
        code_overlay_project_id,
        issuing_machine_id,
        expires_at,
        credential_generation
    ) VALUES (
        derived_role_name,
        source_binding.owner_kind,
        requested_execution_id,
        source_binding.agent_run_id,
        source_binding.session_id,
        source_binding.project_id,
        source_binding.code_overlay_project_id,
        source_binding.issuing_machine_id,
        requested_expires_at,
        next_generation
    ) RETURNING id INTO binding_id;

    INSERT INTO principal_audit_events (
        binding_id,
        event_type,
        managed_execution_id,
        role_name,
        credential_generation,
        project_id
    ) VALUES (
        binding_id,
        'rotate',
        requested_execution_id,
        derived_role_name,
        next_generation,
        source_binding.project_id
    );
    RETURN QUERY SELECT derived_role_name, next_generation;
END
$$;

-- Every credential of a run that may still work: any execution, any issuing machine, with or
-- without a role. A requested revocation is not a finished one.
CREATE FUNCTION gobby_agent_auth.unrevoked_run_bindings(p_run_id uuid)
    RETURNS TABLE(managed_execution_id uuid, credential_generation integer, issuing_machine_id uuid)
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'gobby_agent_auth'
    AS $$
    SELECT pb.managed_execution_id, pb.credential_generation, pb.issuing_machine_id
    FROM gobby_agent_auth.principal_bindings pb
    WHERE pb.agent_run_id = p_run_id AND pb.revoked_at IS NULL
    ORDER BY pb.managed_execution_id, pb.credential_generation
$$;
ALTER FUNCTION gobby_agent_auth.unrevoked_run_bindings(uuid) OWNER TO gobby_agent_issuer;
REVOKE ALL ON FUNCTION gobby_agent_auth.unrevoked_run_bindings(uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION gobby_agent_auth.unrevoked_run_bindings(uuid) TO gobby_daemon_runtime;
