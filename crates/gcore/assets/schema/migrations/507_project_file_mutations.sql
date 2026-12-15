-- An immutable commit witness for project metadata recovery.
CREATE TABLE public.project_file_mutations (
    operation_id uuid PRIMARY KEY,
    project_id uuid NOT NULL,
    candidate_sha256 bytea NOT NULL CHECK (octet_length(candidate_sha256) = 32)
);

REVOKE ALL ON public.project_file_mutations FROM PUBLIC;
-- The default runtime table grants include UPDATE; witnesses only need to be read, inserted, and removed.
REVOKE ALL ON public.project_file_mutations FROM gobby_daemon_runtime;
GRANT SELECT, INSERT, DELETE ON public.project_file_mutations TO gobby_daemon_runtime;
