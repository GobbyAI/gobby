-- Index a bounded key for provider call IDs. Keep unusual valid JSON in a
-- separate bucket so the lookup can still check it without a failing cast.
CREATE INDEX idx_loop_progress_call ON loop_progress (
    session_id,
    progress_type,
    (CASE
        WHEN details IS JSON OBJECT WITH UNIQUE KEYS THEN md5(details::json ->> 'call_id')
        WHEN details IS JSON OBJECT THEN '!'
    END)
)
WHERE (CASE
    WHEN details IS JSON OBJECT WITH UNIQUE KEYS THEN md5(details::json ->> 'call_id')
    WHEN details IS JSON OBJECT THEN '!'
END) IS NOT NULL;
