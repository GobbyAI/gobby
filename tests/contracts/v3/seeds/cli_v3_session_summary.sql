UPDATE sessions AS session
SET transcript_path = checkout.root_path || '/synthetic-session.jsonl',
    summary_markdown = NULL, summary_source_context_hash = NULL
FROM project_checkouts AS checkout JOIN projects ON projects.id = checkout.project_id
WHERE session.id = 'a3110000-0000-4000-8000-000000000001'
  AND checkout.machine_id = '21000000-0000-4000-8000-000000000002'
  AND projects.name = 'cli_v3_sessions_summarize_transcript';
