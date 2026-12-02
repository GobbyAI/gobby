CREATE INDEX idx_code_overlay_pins_overlay_path ON public.code_overlay_pins (overlay_project_id, file_path);

GRANT SELECT (overlay_project_id, file_path, content_hash) ON public.code_overlay_pins TO gobby_agent_issuer;

CREATE POLICY gobby_issuer_retirement_overlay_pins ON public.code_overlay_pins
    FOR SELECT TO gobby_agent_issuer
    USING (overlay_project_id = (SELECT gobby_agent_auth.current_code_overlay_project_id()));

CREATE FUNCTION gobby_agent_auth.code_overlay_retirement_pin_hashes(p_overlay_id uuid, p_file_path text)
    RETURNS SETOF text
    LANGUAGE plpgsql STABLE SECURITY DEFINER
    SET search_path TO pg_catalog, pg_temp
AS $function$
BEGIN
    IF p_overlay_id IS NULL OR p_overlay_id IS DISTINCT FROM gobby_agent_auth.current_code_overlay_project_id() THEN
        RAISE EXCEPTION 'retirement pin lookup requires a binding for the overlay'
            USING ERRCODE = '42501';
    END IF;

    RETURN QUERY SELECT DISTINCT pin.content_hash FROM public.code_overlay_pins AS pin
        WHERE pin.overlay_project_id = p_overlay_id AND pin.file_path = p_file_path;
END
$function$;

ALTER FUNCTION gobby_agent_auth.code_overlay_retirement_pin_hashes(uuid, text) OWNER TO gobby_agent_issuer;
REVOKE ALL ON FUNCTION gobby_agent_auth.code_overlay_retirement_pin_hashes(uuid, text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION gobby_agent_auth.code_overlay_retirement_pin_hashes(uuid, text) TO gobby_gcode_capability;
