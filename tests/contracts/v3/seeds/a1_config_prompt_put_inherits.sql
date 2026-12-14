-- An existing global override whose metadata a body-only save must keep.
INSERT INTO prompts (id, name, description, content, version, variables, scope, enabled)
VALUES (
    '3f0c2a4e-7b1d-4c6a-9e85-2d4b6f1a8c37', 'synthetic/corpus/inherit',
    'Synthetic override description.', 'First body {{ topic }}', '2.5',
    '{"topic": {"type": "str", "required": true, "default": null}}', 'global', TRUE
);
