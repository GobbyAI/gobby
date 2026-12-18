-- Explicit failure text a native writer stores when it marks a run failed. Python rows leave it NULL.
ALTER TABLE public.pipeline_executions ADD COLUMN failure_error text;
