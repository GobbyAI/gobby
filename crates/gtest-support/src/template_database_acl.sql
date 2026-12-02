-- CREATE DATABASE ... TEMPLATE starts the new database with default privileges.
-- Replay the template owner's grants using PostgreSQL's quoting and ACL expansion.
-- $1 is the template name and $2 is the newly created database name.
SELECT CASE WHEN db.datacl IS NULL THEN '' ELSE
    format('REVOKE ALL ON DATABASE %I FROM PUBLIC, %I;', $2::text, pg_get_userbyid(db.datdba))
    || COALESCE((
        SELECT string_agg(
            format(
                'GRANT %s ON DATABASE %I TO %s%s;',
                acl.privilege_type,
                $2::text,
                CASE WHEN acl.grantee = 0 THEN 'PUBLIC'
                     ELSE quote_ident(pg_get_userbyid(acl.grantee)) END,
                CASE WHEN acl.is_grantable THEN ' WITH GRANT OPTION' ELSE '' END
            ),
            E'\n' ORDER BY acl.grantee, acl.privilege_type
        )
        FROM aclexplode(db.datacl) AS acl
    ), '')
END
FROM pg_database AS db
WHERE db.datname = $1::text;
