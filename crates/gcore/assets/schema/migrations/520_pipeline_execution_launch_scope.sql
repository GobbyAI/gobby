-- Native pipeline executions record their original launcher at insertion.
-- Existing rows and new Python rows retain NULL until handled at activation.
ALTER TABLE public.pipeline_executions ADD COLUMN launch_scope jsonb;
