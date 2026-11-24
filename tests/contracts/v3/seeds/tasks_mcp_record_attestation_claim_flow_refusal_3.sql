-- The team of the case project was admitted under a claim flow snapshot whose implement stage
-- moves on only to a docs lane, while the team task is a code task. The snapshot routes other
-- stages than the installed pipeline, so the snapshot keeps governing.
UPDATE pipeline_executions
SET definition_json = '{"name": "synthetic-claim-flow", "version": "2.0.0", "steps": [{"id": "admit", "mcp": {"server": "synthetic", "tool": "admit_team"}}, {"id": "synthetic-implement", "prompt": "Synthetic seat."}, {"id": "synthetic-review", "prompt": "Synthetic seat."}], "claim_flow": {"synthetic-implement": {"agent": "synthetic-worker", "done_when": ["synthetic-implementation"], "next": ["synthetic-docs-review"]}, "synthetic-docs-review": {"agent": "synthetic-reviewer", "done_when": ["synthetic-review"], "categories": ["docs"]}}}'
WHERE project_id = '3fdfe12d-97df-57a2-87ac-ca82f0e44409';
