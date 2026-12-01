-- Settle predicate: true once no dream run is still running, so the run the case started has
-- reached a terminal status.
SELECT NOT EXISTS (SELECT 1 FROM memory_dream_runs WHERE status IN ('running', 'started'));
