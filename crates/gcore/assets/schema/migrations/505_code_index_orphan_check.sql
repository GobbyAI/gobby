GRANT SELECT (id) ON public.code_indexed_projects TO gobby_agent_issuer;
GRANT SELECT (project_id) ON public.code_indexed_project_states TO gobby_agent_issuer;

CREATE POLICY gobby_issuer_orphan_indexed_project ON public.code_indexed_projects
    FOR SELECT TO gobby_agent_issuer
    USING (id = (SELECT gobby_agent_auth.current_project_id()));
CREATE POLICY gobby_issuer_orphan_project_states ON public.code_indexed_project_states
    FOR SELECT TO gobby_agent_issuer
    USING (project_id = (SELECT gobby_agent_auth.current_project_id()));
CREATE POLICY gobby_issuer_orphan_registry_project ON public.projects
    FOR SELECT TO gobby_agent_issuer
    USING (id = (SELECT gobby_agent_auth.current_project_id()));

CREATE FUNCTION gobby_agent_auth.code_index_project_is_orphan(p_project_id uuid)
    RETURNS boolean
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO pg_catalog, pg_temp
AS $function$
BEGIN
    IF p_project_id IS NULL OR NOT EXISTS (
        SELECT 1 FROM gobby_agent_auth.principal_bindings AS binding
        WHERE binding.role_name = session_user::name
          AND binding.owner_kind = 'maintenance'
          AND binding.project_id = p_project_id
          AND binding.code_overlay_project_id IS NULL
          AND binding.revoked_at IS NULL
          AND binding.expires_at > clock_timestamp()
    ) THEN
        RAISE EXCEPTION 'orphan check requires a maintenance binding for the project'
            USING ERRCODE = '42501';
    END IF;

    RETURN EXISTS (SELECT 1 FROM public.code_indexed_projects AS indexed WHERE indexed.id = p_project_id)
        AND NOT EXISTS (
            SELECT 1 FROM public.code_indexed_project_states AS selector WHERE selector.project_id = p_project_id
        )
        AND NOT EXISTS (SELECT 1 FROM public.projects AS registry WHERE registry.id = p_project_id);
END
$function$;

ALTER FUNCTION gobby_agent_auth.code_index_project_is_orphan(uuid) OWNER TO gobby_agent_issuer;
REVOKE ALL ON FUNCTION gobby_agent_auth.code_index_project_is_orphan(uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION gobby_agent_auth.code_index_project_is_orphan(uuid) TO gobby_gcode_capability;
