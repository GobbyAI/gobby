-- Interactive principal finite expiry (#27038). Migration 512's bodies, with three
-- changes. Both functions refuse an expiry that is not finite ('infinity' passed
-- 512's future check), and rotation refuses a missing or non-finite drain deadline
-- (GREATEST ignored NULL, and 'infinity' kept the predecessor's login forever). Each
-- check runs with the other argument checks, before any role or binding is
-- written, so it answers ahead of the 24 hour lifetime trigger. A reuse keeps the
-- later of the stored and requested binding expiry, so a shorter request never
-- moves the binding earlier than a deadline already issued, and reconciliation
-- cannot revoke a generation while a grant issued against it is still valid.
CREATE OR REPLACE FUNCTION gobby_agent_auth.issue_or_reuse_interactive_principal(requested_deployment_token text, requested_machine_id uuid, requested_project_id uuid, requested_session_id uuid, requested_expires_at timestamp with time zone, requested_password text, requested_overlay_project_id uuid)
 RETURNS TABLE(role_name name, credential_generation integer, reused boolean, managed_execution_id uuid)
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'gobby_agent_auth', 'pg_temp'
 SET createrole_self_grant TO ''
 SET password_encryption TO 'scram-sha-256'
AS $function$
DECLARE
existing_binding principal_bindings%ROWTYPE;
derived_role_name NAME;
next_generation INTEGER;
binding_id UUID;
audit_event_type TEXT := 'issue';
stored_until TIMESTAMPTZ;
drain_until TIMESTAMPTZ;
BEGIN
IF requested_deployment_token IS NULL OR requested_deployment_token = '' THEN
RAISE EXCEPTION 'interactive principal requires a deployment token'
USING ERRCODE = '22023';
END IF;
IF requested_machine_id IS NULL THEN
RAISE EXCEPTION 'interactive principal requires a machine id'
USING ERRCODE = '22023';
END IF;
IF requested_project_id IS NULL THEN
RAISE EXCEPTION 'interactive principal requires a project id'
USING ERRCODE = '22023';
END IF;
IF requested_expires_at IS NULL THEN
RAISE EXCEPTION 'managed principal expiry must be in the future'
USING ERRCODE = '22023';
END IF;
IF requested_expires_at <= clock_timestamp() THEN
RAISE EXCEPTION 'managed principal expiry must be in the future'
USING ERRCODE = '22023';
END IF;
IF NOT isfinite(requested_expires_at) THEN
RAISE EXCEPTION 'managed principal expiry must be in the future'
USING ERRCODE = '22023';
END IF;
IF requested_password IS NULL OR requested_password = '' THEN
RAISE EXCEPTION 'managed principal password must not be empty'
USING ERRCODE = '22023';
END IF;
PERFORM gobby_agent_auth.assert_interactive_overlay_registered(
requested_machine_id,
requested_project_id,
requested_overlay_project_id
);
PERFORM pg_advisory_xact_lock(
hashtextextended(
requested_deployment_token || requested_machine_id::TEXT || requested_project_id::TEXT,
0
)
);

SELECT *
INTO existing_binding
FROM principal_bindings
WHERE owner_kind = 'interactive'
AND deployment_token = requested_deployment_token
AND issuing_machine_id = requested_machine_id
AND project_id = requested_project_id
AND code_overlay_project_id IS NOT DISTINCT FROM requested_overlay_project_id
AND revoked_at IS NULL
AND predecessor_drain_deadline IS NULL
ORDER BY credential_generation DESC
LIMIT 1;
IF FOUND THEN
IF requested_expires_at <= existing_binding.issued_at + INTERVAL '24 hours' THEN
UPDATE principal_bindings
SET expires_at = GREATEST(expires_at, requested_expires_at)
WHERE id = existing_binding.id;
SELECT role.rolvaliduntil
INTO stored_until
FROM pg_catalog.pg_roles AS role
WHERE role.rolname = existing_binding.role_name;
IF stored_until IS NULL
OR NOT isfinite(stored_until)
OR stored_until < requested_expires_at
THEN
EXECUTE format(
'ALTER ROLE %I VALID UNTIL %L',
existing_binding.role_name,
requested_expires_at + (requested_expires_at - clock_timestamp())
);
END IF;
RETURN QUERY SELECT existing_binding.role_name,
existing_binding.credential_generation, TRUE,
existing_binding.managed_execution_id;
RETURN;
END IF;
drain_until := GREATEST(
existing_binding.expires_at,
clock_timestamp() + INTERVAL '1 second'
);
UPDATE principal_bindings
SET predecessor_drain_deadline = drain_until,
revocation_requested_at = COALESCE(revocation_requested_at, clock_timestamp())
WHERE id = existing_binding.id;
EXECUTE format(
'ALTER ROLE %I VALID UNTIL %L',
existing_binding.role_name,
drain_until
);
audit_event_type := 'rotate';
END IF;

SELECT COALESCE(MAX(pb.credential_generation), 0) + 1
INTO next_generation
FROM principal_bindings AS pb
WHERE pb.owner_kind = 'interactive'
AND pb.deployment_token = requested_deployment_token
AND pb.issuing_machine_id = requested_machine_id
AND pb.project_id = requested_project_id;
derived_role_name := gobby_agent_auth.interactive_role_name(
requested_deployment_token,
requested_machine_id,
requested_project_id,
next_generation
);
IF EXISTS (
SELECT 1 FROM pg_roles AS role
WHERE role.rolname = derived_role_name
AND shobj_description(role.oid, 'pg_authid') = gobby_agent_auth.role_owner_marker()
)
AND NOT EXISTS (
SELECT 1 FROM principal_bindings AS binding
WHERE binding.role_name = derived_role_name
)
THEN
EXECUTE format('ALTER ROLE %I NOLOGIN', derived_role_name);
EXECUTE format(
'REVOKE %I FROM %I',
'gobby_gcode_capability',
derived_role_name
);
PERFORM pg_terminate_backend(pid, 5000)
FROM pg_stat_activity
WHERE usename = derived_role_name::TEXT
AND pid <> pg_backend_pid();
IF EXISTS (
SELECT 1 FROM pg_stat_activity
WHERE usename = derived_role_name::TEXT
) THEN
RAISE EXCEPTION 'managed principal still has active database sessions'
USING ERRCODE = '55006';
END IF;
EXECUTE format('DROP ROLE %I', derived_role_name);
END IF;
EXECUTE format(
'CREATE ROLE %I LOGIN PASSWORD %L VALID UNTIL %L INHERIT '
'NOSUPERUSER NOCREATEROLE NOCREATEDB NOREPLICATION NOBYPASSRLS',
derived_role_name,
requested_password,
requested_expires_at + (requested_expires_at - clock_timestamp())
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
session_id,
project_id,
code_overlay_project_id,
issuing_machine_id,
deployment_token,
expires_at,
credential_generation
) VALUES (
derived_role_name,
'interactive',
gen_random_uuid(),
requested_session_id,
requested_project_id,
requested_overlay_project_id,
requested_machine_id,
requested_deployment_token,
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
audit_event_type,
(SELECT pb.managed_execution_id FROM principal_bindings AS pb WHERE pb.id = binding_id),
derived_role_name,
next_generation,
requested_project_id
);
RETURN QUERY SELECT derived_role_name, next_generation, FALSE,
(SELECT pb.managed_execution_id FROM principal_bindings AS pb WHERE pb.id = binding_id);
END
$function$;

CREATE OR REPLACE FUNCTION gobby_agent_auth.rotate_interactive_principal(requested_deployment_token text, requested_machine_id uuid, requested_project_id uuid, requested_session_id uuid, requested_expires_at timestamp with time zone, requested_password text, requested_drain_until timestamp with time zone, requested_overlay_project_id uuid)
 RETURNS TABLE(role_name name, credential_generation integer, managed_execution_id uuid)
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'gobby_agent_auth', 'pg_temp'
 SET createrole_self_grant TO ''
 SET password_encryption TO 'scram-sha-256'
AS $function$
DECLARE
existing_binding principal_bindings%ROWTYPE;
derived_role_name NAME;
next_generation INTEGER;
binding_id UUID;
drain_until TIMESTAMPTZ;
BEGIN
IF requested_deployment_token IS NULL OR requested_deployment_token = '' THEN
RAISE EXCEPTION 'interactive principal requires a deployment token'
USING ERRCODE = '22023';
END IF;
IF requested_machine_id IS NULL THEN
RAISE EXCEPTION 'interactive principal requires a machine id'
USING ERRCODE = '22023';
END IF;
IF requested_project_id IS NULL THEN
RAISE EXCEPTION 'interactive principal requires a project id'
USING ERRCODE = '22023';
END IF;
IF requested_expires_at IS NULL THEN
RAISE EXCEPTION 'managed principal expiry must be in the future'
USING ERRCODE = '22023';
END IF;
IF requested_expires_at <= clock_timestamp() THEN
RAISE EXCEPTION 'managed principal expiry must be in the future'
USING ERRCODE = '22023';
END IF;
IF NOT isfinite(requested_expires_at) THEN
RAISE EXCEPTION 'managed principal expiry must be in the future'
USING ERRCODE = '22023';
END IF;
IF requested_password IS NULL OR requested_password = '' THEN
RAISE EXCEPTION 'managed principal password must not be empty'
USING ERRCODE = '22023';
END IF;
PERFORM gobby_agent_auth.assert_interactive_overlay_registered(
requested_machine_id,
requested_project_id,
requested_overlay_project_id
);
PERFORM pg_advisory_xact_lock(
hashtextextended(
requested_deployment_token || requested_machine_id::TEXT || requested_project_id::TEXT,
0
)
);
SELECT *
INTO existing_binding
FROM principal_bindings
WHERE owner_kind = 'interactive'
AND deployment_token = requested_deployment_token
AND issuing_machine_id = requested_machine_id
AND project_id = requested_project_id
AND code_overlay_project_id IS NOT DISTINCT FROM requested_overlay_project_id
AND revoked_at IS NULL
AND predecessor_drain_deadline IS NULL
ORDER BY credential_generation DESC
LIMIT 1;
IF NOT FOUND THEN
RAISE EXCEPTION 'interactive rotation requires an active principal'
USING ERRCODE = '42501';
END IF;
IF requested_drain_until IS NULL OR NOT isfinite(requested_drain_until) THEN
RAISE EXCEPTION 'managed principal expiry must be in the future'
USING ERRCODE = '22023';
END IF;
drain_until := GREATEST(requested_drain_until, clock_timestamp() + INTERVAL '1 second');
UPDATE principal_bindings
SET predecessor_drain_deadline = drain_until,
revocation_requested_at = COALESCE(revocation_requested_at, clock_timestamp())
WHERE id = existing_binding.id;
EXECUTE format(
'ALTER ROLE %I VALID UNTIL %L',
existing_binding.role_name,
drain_until
);
SELECT COALESCE(MAX(pb.credential_generation), 0) + 1
INTO next_generation
FROM principal_bindings AS pb
WHERE pb.owner_kind = 'interactive'
AND pb.deployment_token = requested_deployment_token
AND pb.issuing_machine_id = requested_machine_id
AND pb.project_id = requested_project_id;
derived_role_name := gobby_agent_auth.interactive_role_name(
requested_deployment_token,
requested_machine_id,
requested_project_id,
next_generation
);
IF EXISTS (
SELECT 1 FROM pg_roles AS role
WHERE role.rolname = derived_role_name
AND shobj_description(role.oid, 'pg_authid') = gobby_agent_auth.role_owner_marker()
)
AND NOT EXISTS (
SELECT 1 FROM principal_bindings AS binding
WHERE binding.role_name = derived_role_name
)
THEN
EXECUTE format('ALTER ROLE %I NOLOGIN', derived_role_name);
EXECUTE format(
'REVOKE %I FROM %I',
'gobby_gcode_capability',
derived_role_name
);
PERFORM pg_terminate_backend(pid, 5000)
FROM pg_stat_activity
WHERE usename = derived_role_name::TEXT
AND pid <> pg_backend_pid();
IF EXISTS (
SELECT 1 FROM pg_stat_activity
WHERE usename = derived_role_name::TEXT
) THEN
RAISE EXCEPTION 'managed principal still has active database sessions'
USING ERRCODE = '55006';
END IF;
EXECUTE format('DROP ROLE %I', derived_role_name);
END IF;
EXECUTE format(
'CREATE ROLE %I LOGIN PASSWORD %L VALID UNTIL %L INHERIT '
'NOSUPERUSER NOCREATEROLE NOCREATEDB NOREPLICATION NOBYPASSRLS',
derived_role_name,
requested_password,
requested_expires_at + (requested_expires_at - clock_timestamp())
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
session_id,
project_id,
code_overlay_project_id,
issuing_machine_id,
deployment_token,
expires_at,
credential_generation
) VALUES (
derived_role_name,
'interactive',
gen_random_uuid(),
requested_session_id,
requested_project_id,
requested_overlay_project_id,
requested_machine_id,
requested_deployment_token,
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
(SELECT pb.managed_execution_id FROM principal_bindings AS pb WHERE pb.id = binding_id),
derived_role_name,
next_generation,
requested_project_id
);
RETURN QUERY SELECT derived_role_name, next_generation,
(SELECT pb.managed_execution_id FROM principal_bindings AS pb WHERE pb.id = binding_id);
END
$function$;
