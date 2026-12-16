-- Native merge attempt identity and recovery phase. Legacy resolutions have no operation proof.
ALTER TABLE public.merge_resolutions ADD COLUMN git_operation jsonb;
