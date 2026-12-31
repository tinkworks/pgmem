SELECT 1 OPERATOR(pg_catalog.=) ANY (ARRAY[1])::text::varchar || 'x', 1 OPERATOR(pg_catalog.=) ALL (SELECT 1)::int + 1
