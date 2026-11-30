-- Clears the rationale of the second memory the case's http steps create, after it was embedded
-- with its rationale, so the search finds one hit with a rationale and one without.
UPDATE memories SET rationale = NULL WHERE project_id = '2037ea96-dcf9-53de-b3c6-454747111cae' AND content = 'The corpus surfaces a pinned memory without a reason.';
