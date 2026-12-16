-- The installed definition bound by a successful session activation.
CREATE TABLE public.session_agent_definition_bindings (
    session_id uuid PRIMARY KEY REFERENCES public.sessions (id) ON DELETE CASCADE,
    session_project_id uuid,
    definition_id uuid NOT NULL REFERENCES public.agent_definitions (id) ON DELETE CASCADE
);

CREATE INDEX session_agent_definition_bindings_definition_id_idx
    ON public.session_agent_definition_bindings (definition_id);

REVOKE ALL ON public.session_agent_definition_bindings FROM PUBLIC;
REVOKE ALL ON public.session_agent_definition_bindings FROM gobby_daemon_runtime;
GRANT SELECT, INSERT, UPDATE ON public.session_agent_definition_bindings TO gobby_daemon_runtime;
