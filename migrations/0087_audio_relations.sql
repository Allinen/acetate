-- Relation kinds used by automatic audio relation detection (`same_beat`, `contains` / `contained_in`).
-- Notice `contains` and `contained_in` reference each other via `inverse`, so insert both in one statement.
INSERT INTO vocabulary (list, word, inverse, data, locked) VALUES
    ('relation_kind', 'same_beat',    'same_beat',    jsonb_build_object('template', '%A shares a beat with %B'), false),
    ('relation_kind', 'contains',     'contained_in', jsonb_build_object('template', '%A contains %B'),           false),
    ('relation_kind', 'contained_in', 'contains',     jsonb_build_object('template', '%A is contained in %B'),    false)
ON CONFLICT (list, word) DO NOTHING;
