-- The team of the case project was admitted under a claim flow snapshot whose one stage asks the
-- worker seat for a second kind its definition cannot write. The snapshot routes other stages than
-- the installed pipeline, so the snapshot keeps governing and the stage can never complete.
UPDATE pipeline_executions
SET definition_json = '{"name": "synthetic-claim-flow", "version": "2.0.0", "steps": [{"id": "admit", "mcp": {"server": "synthetic", "tool": "admit_team"}}, {"id": "synthetic-implement", "prompt": "Synthetic seat."}, {"id": "synthetic-review", "prompt": "Synthetic seat."}], "claim_flow": {"synthetic-implement": {"agent": "synthetic-worker", "done_when": ["synthetic-implementation", "synthetic-review"]}}}'
WHERE project_id = '219604b2-8cf0-5632-b4d5-1451b383cb10';
