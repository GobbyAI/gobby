-- The caller's last agent reply is the embedded text (content and rationale) of the memory the case's http step creates, so the fallback search finds that memory.
UPDATE sessions SET last_assistant_content = E'Corpus memory the surface fallback finds.\n\nWhy: Recorded by the memory corpus.' WHERE external_id = 'memory_mcp_surface_memories_turn_six_word_skill_load/caller';
