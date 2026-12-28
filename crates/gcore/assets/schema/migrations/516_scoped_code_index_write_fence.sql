-- Managed code-index children can check a daemon epoch without reading the
-- deployment's signing secret. The function owns the shared transaction lock
-- until commit or rollback, just as the daemon's write-fence prelude does.
DO $migration$
DECLARE
    app_schema name := pg_catalog.current_schema();
BEGIN
    IF NOT EXISTS (
        SELECT FROM pg_catalog.pg_roles WHERE rolname = 'gobby_code_fence_reader'
    ) THEN
        BEGIN
            CREATE ROLE gobby_code_fence_reader
                NOLOGIN NOSUPERUSER NOINHERIT NOCREATEROLE NOCREATEDB
                NOREPLICATION NOBYPASSRLS;
        EXCEPTION WHEN duplicate_object OR unique_violation THEN
            -- Another database may have created the cluster role.
            NULL;
        END;
    END IF;

    IF NOT EXISTS (
        SELECT FROM pg_catalog.pg_roles AS r
        WHERE r.rolname = 'gobby_code_fence_reader'
          AND NOT (r.rolcanlogin OR r.rolsuper OR r.rolinherit OR r.rolcreaterole
                   OR r.rolcreatedb OR r.rolreplication OR r.rolbypassrls)
          AND NOT EXISTS (
              SELECT FROM pg_catalog.pg_auth_members AS m
              WHERE m.roleid = r.oid OR m.member = r.oid
          )
    ) THEN
        RAISE EXCEPTION 'gobby_code_fence_reader exists with an unexpected role shape';
    END IF;

    EXECUTE pg_catalog.format('GRANT USAGE ON SCHEMA %I TO gobby_code_fence_reader', app_schema);
    EXECUTE pg_catalog.format(
        'GRANT SELECT (deployment_token, fencing_epoch) ON TABLE %I.deployment_runtime
         TO gobby_code_fence_reader',
        app_schema
    );
    EXECUTE pg_catalog.format($ddl$
        CREATE FUNCTION %1$I.gobby_admit_code_index_write(
            requested_token text, requested_epoch bigint
        ) RETURNS boolean
        LANGUAGE plpgsql
        VOLATILE
        SECURITY DEFINER
        SET search_path = pg_catalog, pg_temp
        AS $guard$
        DECLARE
            live_epoch bigint;
        BEGIN
            IF requested_token IS NULL OR requested_token = '' OR requested_epoch IS NULL
                OR pg_catalog.current_setting('transaction_isolation') <> 'read committed'
            THEN
                RETURN false;
            END IF;
            -- Match deployment_advisory_key's signed big-endian SHA-256 prefix.
            PERFORM pg_catalog.pg_advisory_xact_lock_shared(
                ('x' || pg_catalog.substr(pg_catalog.encode(pg_catalog.sha256(
                    pg_catalog.convert_to(
                        'gobby:' || requested_token || ':agent-terminal-transition', 'UTF8'
                    )
                ), 'hex'), 1, 16))::bit(64)::bigint
            );
            -- Read in a new statement snapshot after waiting for a rotating lease.
            SELECT runtime.fencing_epoch INTO live_epoch
            FROM %1$I.deployment_runtime AS runtime
            WHERE runtime.deployment_token = requested_token;
            RETURN COALESCE(live_epoch = requested_epoch, false);
        END;
        $guard$
    $ddl$, app_schema);
    EXECUTE pg_catalog.format(
        'ALTER FUNCTION %I.gobby_admit_code_index_write(text, bigint)
         OWNER TO gobby_code_fence_reader',
        app_schema
    );
    EXECUTE pg_catalog.format(
        'REVOKE ALL ON FUNCTION %I.gobby_admit_code_index_write(text, bigint)
         FROM PUBLIC, gobby_daemon_runtime',
        app_schema
    );
    EXECUTE pg_catalog.format(
        'GRANT EXECUTE ON FUNCTION %I.gobby_admit_code_index_write(text, bigint)
         TO gobby_gcode_capability',
        app_schema
    );
END;
$migration$;
