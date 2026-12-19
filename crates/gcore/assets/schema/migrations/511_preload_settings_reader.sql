-- Preload settings reader (#26874). GET /api/admin/status reports the hub's
-- shared_preload_libraries, a setting only superusers and pg_read_all_settings
-- members may read. This function is the one fixed read the daemon runtime role
-- may call: SECURITY DEFINER, owned by gobby_settings_reader, a NOLOGIN role that
-- holds pg_read_all_settings (INHERIT TRUE, SET FALSE) and nothing else, has no
-- members, and owns only this function.
--
-- Precondition: the migrating role is a superuser, as baseline.sql's
-- GRANT pg_signal_backend already requires. Under it PostgreSQL 16+ records no
-- implicit creator grant on the new role, so the no-members check holds.
--
-- Roles are cluster-wide. A role created by this migration in another database,
-- or concurrently, is accepted only when its shape matches; any other role of that
-- name is refused, never repaired.
DO $reader_role$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'gobby_settings_reader') THEN
        BEGIN
            CREATE ROLE gobby_settings_reader
                NOLOGIN NOSUPERUSER INHERIT NOCREATEROLE NOCREATEDB
                NOREPLICATION NOBYPASSRLS;
            GRANT pg_read_all_settings TO gobby_settings_reader
                WITH ADMIN FALSE, INHERIT TRUE, SET FALSE;
        EXCEPTION WHEN duplicate_object OR unique_violation THEN
            -- Another migration run created it first; the shape check decides.
            NULL;
        END;
    END IF;

    IF NOT EXISTS (
        SELECT 1 FROM pg_roles r
        WHERE r.rolname = 'gobby_settings_reader'
          AND NOT r.rolcanlogin AND NOT r.rolsuper AND NOT r.rolcreaterole
          AND NOT r.rolcreatedb AND NOT r.rolreplication AND NOT r.rolbypassrls
          AND r.rolinherit
    )
    OR (
        SELECT count(*) FROM pg_auth_members m
        JOIN pg_roles member ON member.oid = m.member
        WHERE member.rolname = 'gobby_settings_reader'
    ) <> 1
    OR NOT EXISTS (
        SELECT 1 FROM pg_auth_members m
        JOIN pg_roles granted ON granted.oid = m.roleid
        JOIN pg_roles member ON member.oid = m.member
        WHERE member.rolname = 'gobby_settings_reader'
          AND granted.rolname = 'pg_read_all_settings'
          AND NOT m.admin_option AND m.inherit_option AND NOT m.set_option
    )
    OR EXISTS (
        SELECT 1 FROM pg_auth_members m
        JOIN pg_roles r ON r.oid = m.roleid
        WHERE r.rolname = 'gobby_settings_reader'
    ) THEN
        RAISE EXCEPTION 'gobby_settings_reader exists with a shape this migration did not create';
    END IF;
END
$reader_role$;

CREATE OR REPLACE FUNCTION gobby_shared_preload_libraries()
    RETURNS text
    LANGUAGE sql
    STABLE
    SECURITY DEFINER
    SET search_path = pg_catalog, pg_temp
AS $reader$SELECT current_setting('shared_preload_libraries')$reader$;

ALTER FUNCTION gobby_shared_preload_libraries() OWNER TO gobby_settings_reader;
REVOKE ALL ON FUNCTION gobby_shared_preload_libraries() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION gobby_shared_preload_libraries() TO gobby_daemon_runtime;
