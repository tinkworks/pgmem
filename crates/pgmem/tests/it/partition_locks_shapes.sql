-- Statements of partition_locks_match_postgres_on_reviewed_shapes (partition_pruning_oracle.rs):
-- the shapes the reviews of #420 ran, on the SHAPES tables. ` | ` then the values bound to $1, $2, ...
-- Bound keys, one table
SELECT v FROM t WHERE k = $1 | 2
UPDATE t SET v = $2 WHERE k = $1 | 2;5
DELETE FROM t WHERE k = $1 | 2
SELECT v FROM t WHERE k = ANY ($1) | {2}
SELECT v FROM t WHERE k = ANY ($1::int[]) | {2,7}
SELECT v FROM t WHERE k = ANY ($1) | {1,2}
SELECT v FROM t WHERE k = $1 LIMIT 1 | 2
SELECT count(*) FROM t WHERE k IN ($1, $2) | 2;7
SELECT v FROM t WHERE k = $1 OR k = $2 | 2;7
SELECT v FROM t WHERE k = $1 OR v > 0 | 2
SELECT v FROM t WHERE k = $1::bigint | 2
SELECT v FROM t WHERE k = $1 + 0 | 2
SELECT v FROM t WHERE k = $1 | 7
SELECT v FROM t WHERE k >= $1 | 2
SELECT v FROM t WHERE k <> $1 | 1
SELECT v FROM t WHERE k NOT IN ($1, $2) | 2;7
SELECT v FROM t WHERE k = $1 AND k = $2 | 2;1
SELECT v FROM t WHERE k BETWEEN $1 AND $2 | 2;7
UPDATE t SET k = $2 WHERE k = $1 | 2;7
WITH c AS (SELECT v FROM t WHERE k = $1) SELECT * FROM c | 2
SELECT v FROM rg WHERE k = $1 | 15
SELECT v FROM rg WHERE k >= $1 AND k < $2 | 10;20
SELECT v FROM rg WHERE k < $1 | 10
DELETE FROM rg WHERE k = $1 | 5
SELECT v FROM s WHERE k = $1 | b
SELECT z FROM h WHERE k = $1 | 1
SELECT z FROM h WHERE k IN ($1, $2) | 1;3
-- Constants, one table
SELECT * FROM t WHERE k = 2
SELECT * FROM b WHERE k = 2
SELECT * FROM g WHERE k = 2
SELECT * FROM s WHERE k = 'a'
SELECT * FROM v WHERE k = 'a'
SELECT v FROM t WHERE k IS NULL
SELECT v FROM t WHERE k NOT IN (1)
SELECT v FROM t WHERE NOT (k = 1)
SELECT v FROM t WHERE k = (SELECT 2)
SELECT v FROM rg WHERE k = 5
SELECT v FROM rg WHERE k < 0
SELECT * FROM h WHERE k IS NULL
SELECT * FROM h WHERE k < 1
SELECT * FROM h WHERE k <> 1
SELECT * FROM h WHERE k = 1 OR k = 2
SELECT * FROM h WHERE k = ANY ('{2,4}')
SELECT * FROM m WHERE a = 1
SELECT * FROM m WHERE a > 3
SELECT * FROM m WHERE k = 1
SELECT * FROM m WHERE a = 1 AND k < 2
SELECT * FROM m WHERE a = 0 AND k < 3
SELECT * FROM t WHERE k <> 2
SELECT * FROM t WHERE (k = 1 OR k IS NULL)
SELECT * FROM t WHERE (k = 1 OR k IS NULL) AND k <> 2
SELECT * FROM t WHERE k IS NULL AND k <> 2
SELECT * FROM t WHERE (k = 1 OR k IS NULL) AND k <> ALL ('{2}'::int[])
SELECT * FROM t WHERE (k = 1 OR k IS NULL) AND k < 5
SELECT * FROM t WHERE (k = 1 OR k IS NULL) AND k = 1
SELECT * FROM t WHERE (k = 2 OR k IS NULL) AND k IN (1, 2)
-- Routing
UPDATE t SET k = 7 WHERE k = 2
UPDATE t SET k = 1 WHERE k = 7
-- Constant folding stops at false
SELECT * FROM t WHERE 1 = 0 AND k < 3 + 2147483647
SELECT * FROM t WHERE k < 3 + 2147483647 AND 1 = 0
SELECT * FROM b WHERE 1 = 0 AND k < 3 + 9223372036854775807
SELECT * FROM t WHERE (1 = 0 OR k = 1) AND k < 3 + 2147483647
SELECT * FROM t WHERE NOT (1 = 0 OR k < 3 + 2147483647)
SELECT * FROM t WHERE k = 1 AND (k = 2 OR 1 = 1 OR k < 3 + 2147483647)
SELECT * FROM t WHERE (k = 2 OR k < 3 + 2147483647) AND 1 = 0
SELECT * FROM t WHERE 1 = 0 AND (k = 2 OR k < 3 + 2147483647)
SELECT * FROM t WHERE NULL AND k < 3 + 2147483647
SELECT * FROM t WHERE 1 = 0 AND k = 1 AND k < 3 + 2147483647
SELECT * FROM t WHERE k = 1 AND 1 = 0 AND k < 3 + 2147483647
SELECT * FROM t JOIN q ON q.k < 3 + 2147483647 WHERE 1 = 0
SELECT * FROM t JOIN q ON 1 = 0 WHERE q.k < 3 + 2147483647
SELECT * FROM p JOIN q ON q.k < 3 + 2147483647 WHERE 1 = 0
SELECT * FROM t WHERE 1 = 0 AND v < 3 + 2147483647
SELECT * FROM t WHERE k = 1 AND 'a' = 'b' AND k < 3 + 2147483647
SELECT * FROM t WHERE $1 = 0 AND k < 3 + 2147483647 | 1
-- Equivalence classes, inner joins
SELECT * FROM t JOIN q ON q.k = t.k WHERE t.k = 2
SELECT * FROM t JOIN q ON q.k = t.k WHERE q.k = 2
SELECT * FROM t JOIN q ON q.k = t.k WHERE q.k = $1 | 2
SELECT * FROM t JOIN q ON q.k = t.k JOIN r ON r.k = q.k WHERE r.k = 2
SELECT * FROM t, q, r WHERE t.k = q.k AND q.k = r.k AND t.k = $1 | 2
SELECT t.v FROM t JOIN p ON p.k = t.k WHERE t.k = $1 | 2
SELECT t.v FROM t JOIN p ON p.k = t.k WHERE p.k = 2
DELETE FROM t USING p WHERE t.k = p.k AND t.k = $1 | 2
UPDATE t SET v = 1 FROM p WHERE t.k = p.k AND t.k = $1 | 2
DELETE FROM t USING q WHERE q.k = t.k AND q.k = $1 | 2
UPDATE t SET v = t.v FROM q WHERE q.k = t.k AND q.k = 2
SELECT * FROM t JOIN q ON q.k = t.k WHERE t.k > 1
SELECT * FROM t JOIN q ON q.k = t.k + 0 WHERE t.k = 2
SELECT * FROM t JOIN q ON q.k = t.k WHERE t.k = 1 OR t.k = 2
-- Outer joins
SELECT * FROM t LEFT JOIN q ON t.k = q.k AND q.k = 7
SELECT * FROM t LEFT JOIN q ON t.k = q.k WHERE q.k = 7
SELECT * FROM t LEFT JOIN q ON t.k = q.k WHERE q.k IS NULL
SELECT * FROM t LEFT JOIN q ON t.k = q.k JOIN p ON q.k IS NULL
SELECT * FROM t LEFT JOIN q ON t.k = q.k JOIN p ON q.k = 7
SELECT * FROM q RIGHT JOIN t ON t.k = q.k AND q.k = 7
SELECT * FROM t LEFT JOIN q ON q.k = t.k WHERE t.k = 7
SELECT * FROM t LEFT JOIN q ON q.k = t.k AND q.k = 7
SELECT * FROM t LEFT JOIN q ON q.k = t.k WHERE q.k = 2
SELECT * FROM t LEFT JOIN (q JOIN r ON r.k = q.k) ON q.k = t.k WHERE t.k = 2
SELECT * FROM t LEFT JOIN q ON q.k = t.k WHERE (q.k = 2 OR q.k IS NULL) AND q.k <> ALL ('{}'::int[])
SELECT * FROM t LEFT JOIN q ON q.k = t.k::numeric WHERE t.k = 2
SELECT * FROM t LEFT JOIN q ON q.k::numeric = t.k WHERE t.k = 2
SELECT * FROM t LEFT JOIN q ON q.k = t.k + 0 WHERE t.k = 2
-- USING and FULL JOIN
SELECT * FROM t FULL JOIN q USING (k) WHERE k = 2
SELECT * FROM t FULL JOIN q USING (k) WHERE k > 1
SELECT * FROM t FULL JOIN q USING (k) WHERE k IN (2, 3)
SELECT * FROM t FULL JOIN q ON q.k = t.k WHERE COALESCE(t.k, q.k) = 2
SELECT * FROM t FULL JOIN q ON t.k = q.k WHERE COALESCE(q.k, t.k) = 2
SELECT * FROM t FULL JOIN q ON t.k = q.k WHERE COALESCE(t.k, q.k) = 2
SELECT * FROM t FULL JOIN b USING (k) WHERE k = 2
SELECT * FROM t LEFT JOIN b USING (k) WHERE k = 2
SELECT * FROM b RIGHT JOIN t USING (k) WHERE k = 2
SELECT * FROM t JOIN b USING (k) WHERE k = 2
SELECT * FROM b LEFT JOIN t USING (k) WHERE k = 2
SELECT * FROM t LEFT JOIN q USING (k) WHERE k = 2
SELECT * FROM t JOIN q USING (k) WHERE k = 2
SELECT * FROM (t FULL JOIN q USING (k)) FULL JOIN b USING (k) WHERE k = 2
-- Domain over int with int, domain over text with text
SELECT * FROM t LEFT JOIN d USING (k) WHERE k = 2
SELECT * FROM d LEFT JOIN t USING (k) WHERE k = 2
SELECT * FROM t JOIN d USING (k) WHERE k = 2
SELECT * FROM d JOIN t USING (k) WHERE k = 2
SELECT * FROM t FULL JOIN d USING (k) WHERE k = 2
SELECT * FROM t LEFT JOIN d ON d.k = t.k WHERE t.k = 2
SELECT * FROM d LEFT JOIN t ON t.k = d.k WHERE d.k = 2
SELECT * FROM x LEFT JOIN s USING (k) WHERE k = 'a'
SELECT * FROM s JOIN x USING (k) WHERE k = 'a'
SELECT * FROM x FULL JOIN s USING (k) WHERE k = 'a'
-- varchar and text
SELECT * FROM v FULL JOIN w USING (k) WHERE k = 'a'
SELECT * FROM v FULL JOIN w USING (k) WHERE k = 'b'
SELECT * FROM v FULL JOIN w USING (k) WHERE k = $1 | a
SELECT * FROM v LEFT JOIN w USING (k) WHERE k = 'a'
SELECT * FROM v JOIN w USING (k) WHERE k = 'a'
SELECT * FROM s FULL JOIN v USING (k) WHERE k = 'a'
SELECT * FROM v FULL JOIN s USING (k) WHERE k = 'a'
SELECT * FROM s LEFT JOIN v USING (k) WHERE k = 'a'
SELECT * FROM v LEFT JOIN s USING (k) WHERE k = 'a'
SELECT * FROM v RIGHT JOIN s USING (k) WHERE k = 'a'
SELECT * FROM v FULL JOIN w ON v.k = w.k WHERE COALESCE(v.k, w.k) = 'a'
SELECT * FROM v FULL JOIN w ON v.k = w.k WHERE COALESCE(v.k, w.k)::text = 'a'
SELECT * FROM v FULL JOIN w ON v.k = w.k WHERE COALESCE(v.k::text, w.k::text) = 'a'
SELECT * FROM v FULL JOIN w ON v.k = w.k WHERE COALESCE(v.k::text, w.k) = 'a'
SELECT * FROM v FULL JOIN w ON v.k = w.k WHERE COALESCE(v.k, w.k::text) = 'a'
SELECT * FROM v FULL JOIN w ON v.k::text = w.k::text WHERE COALESCE(v.k, w.k) = 'a'
SELECT * FROM v FULL JOIN s ON v.k = s.k WHERE COALESCE(v.k, s.k) = 'a'
SELECT * FROM v FULL JOIN s ON v.k = s.k WHERE COALESCE(v.k::text, s.k) = 'a'
SELECT * FROM s FULL JOIN v ON v.k = s.k WHERE COALESCE(s.k, v.k) = 'a'
SELECT * FROM v FULL JOIN s USING (k) WHERE k = $1 | a
SELECT * FROM (v FULL JOIN w USING (k)) LEFT JOIN s USING (k) WHERE k = 'a'
SELECT * FROM (v FULL JOIN w USING (k)) JOIN s USING (k) WHERE k = 'a'
SELECT * FROM s JOIN (v FULL JOIN w USING (k)) USING (k) WHERE k = 'a'
SELECT * FROM s LEFT JOIN (v FULL JOIN w USING (k)) USING (k) WHERE k = 'a'
SELECT * FROM (v FULL JOIN w USING (k)) FULL JOIN s USING (k) WHERE k = 'a'
SELECT * FROM (s FULL JOIN v USING (k)) FULL JOIN w USING (k) WHERE k = 'a'
SELECT * FROM s FULL JOIN (v FULL JOIN w USING (k)) USING (k) WHERE k = 'a'
SELECT * FROM s FULL JOIN (v JOIN w USING (k)) USING (k) WHERE k = 'a'
SELECT * FROM (v JOIN s USING (k)) FULL JOIN w USING (k) WHERE k = 'a'
SELECT * FROM (v LEFT JOIN s USING (k)) FULL JOIN w USING (k) WHERE k = 'a'
SELECT * FROM (s LEFT JOIN v USING (k)) FULL JOIN w USING (k) WHERE k = 'a'
SELECT * FROM (v RIGHT JOIN s USING (k)) FULL JOIN w USING (k) WHERE k = 'a'
SELECT * FROM v JOIN s USING (k) WHERE k = 'a'
SELECT * FROM x FULL JOIN v USING (k) WHERE k = 'a'
SELECT * FROM v FULL JOIN x USING (k) WHERE k = 'a'
SELECT * FROM v FULL JOIN w USING (k) WHERE k = 'a' AND v.k = 'a'
SELECT * FROM d FULL JOIN km USING (k) WHERE k = 2
SELECT * FROM km FULL JOIN d USING (k) WHERE k = $1 | 2
SELECT * FROM d FULL JOIN km ON d.k = km.k WHERE COALESCE(d.k, km.k) = 2
SELECT * FROM d FULL JOIN km ON d.k = km.k WHERE COALESCE(d.k::int, km.k) = 2
SELECT * FROM km FULL JOIN t USING (k) WHERE k = 2
SELECT * FROM t FULL JOIN km USING (k) WHERE k = 2
SELECT * FROM (d FULL JOIN km USING (k)) LEFT JOIN t USING (k) WHERE k = 2
SELECT * FROM (d FULL JOIN km USING (k)) FULL JOIN t USING (k) WHERE k = 2
SELECT * FROM t FULL JOIN (d FULL JOIN km USING (k)) USING (k) WHERE k = 2
SELECT * FROM d LEFT JOIN km USING (k) WHERE k = 2
-- int and numeric
SELECT * FROM t JOIN n USING (k) WHERE k = 2
SELECT * FROM t LEFT JOIN n USING (k) WHERE k = 2
SELECT * FROM n LEFT JOIN t USING (k) WHERE k = 2
SELECT * FROM t FULL JOIN n USING (k) WHERE k = 2
SELECT * FROM n LEFT JOIN t ON t.k = n.k WHERE n.k = 2
SELECT * FROM t FULL JOIN n ON t.k = n.k WHERE COALESCE(t.k, n.k) = 2
SELECT * FROM t JOIN n ON t.k = n.k WHERE n.k = 2
-- int, smallint and bigint
SELECT * FROM g LEFT JOIN t USING (k) WHERE k = 2
SELECT * FROM t LEFT JOIN g USING (k) WHERE k = 2
SELECT * FROM g FULL JOIN b USING (k) WHERE k = 2
SELECT * FROM g JOIN b USING (k) WHERE k = 2
-- Nested and mixed
SELECT * FROM (t FULL JOIN r USING (k)) FULL JOIN q USING (k) WHERE k = 2
SELECT * FROM (t FULL JOIN r USING (k)) LEFT JOIN q USING (k) WHERE k = 2
SELECT * FROM (t FULL JOIN r ON t.k = r.k) LEFT JOIN q ON COALESCE(t.k, r.k) = q.k WHERE COALESCE(t.k, r.k) = 2
SELECT * FROM (t FULL JOIN r ON t.k = r.k) LEFT JOIN q ON q.k = COALESCE(t.k, r.k) WHERE COALESCE(t.k, r.k) = 2
SELECT * FROM (t LEFT JOIN r USING (k)) FULL JOIN q USING (k) WHERE k = 2
SELECT * FROM (t FULL JOIN b USING (k)) FULL JOIN q USING (k) WHERE k = 2
SELECT * FROM (t FULL JOIN r USING (k)) FULL JOIN b USING (k) WHERE k = 2
SELECT * FROM q FULL JOIN (t FULL JOIN r USING (k)) USING (k) WHERE k = 2
SELECT * FROM (t FULL JOIN r USING (k)) JOIN q USING (k) WHERE k = 2
SELECT * FROM (t FULL JOIN r ON t.k = r.k) FULL JOIN q ON COALESCE(t.k, r.k) = q.k WHERE COALESCE(COALESCE(t.k, r.k), q.k) = 2
SELECT * FROM (t FULL JOIN r ON t.k = r.k) FULL JOIN q ON q.k = COALESCE(t.k, r.k) WHERE COALESCE(COALESCE(t.k, r.k), q.k) = 2
SELECT * FROM (t FULL JOIN r ON t.k = r.k) FULL JOIN q ON COALESCE(t.k, r.k) = q.k WHERE COALESCE(COALESCE(r.k, t.k), q.k) = 2
SELECT * FROM (t FULL JOIN r ON r.k = t.k) FULL JOIN q ON COALESCE(t.k, r.k) = q.k WHERE COALESCE(COALESCE(t.k, r.k), q.k) = 2
SELECT * FROM (t FULL JOIN r USING (k)) AS j FULL JOIN q USING (k) WHERE k = 2
SELECT * FROM t FULL JOIN r USING (k) FULL JOIN q USING (k) FULL JOIN b USING (k) WHERE k = 2
SELECT * FROM (t FULL JOIN r USING (k)) FULL JOIN q USING (k) WHERE k = 2 AND t.k = 2
SELECT * FROM t FULL JOIN r USING (k) WHERE k = 2 AND r.k IS NULL
SELECT * FROM p LEFT JOIN (t FULL JOIN r USING (k)) USING (k) WHERE k = 2
SELECT * FROM (t FULL JOIN r USING (k)) RIGHT JOIN p USING (k) WHERE k = 2
SELECT * FROM t FULL JOIN r USING (k) WHERE k = $1 | 2
SELECT * FROM (t FULL JOIN r USING (k)) FULL JOIN q USING (k) WHERE k = $1 | 2
SELECT * FROM (t FULL JOIN r USING (k)) LEFT JOIN q USING (k) WHERE k = $1 | 2
-- ANY, ALL and || under an outer join (it stays one unless the condition is strict)
SELECT * FROM p LEFT JOIN t ON t.k = p.k WHERE t.k = 1 OR t.k IS NULL
SELECT * FROM p LEFT JOIN t ON t.k = p.k WHERE (t.k = 1 OR t.k IS NULL) AND t.k <> 2
SELECT * FROM t JOIN p ON t.k = p.k WHERE (t.k = 1 OR t.k IS NULL) AND t.k <> 2
SELECT * FROM p LEFT JOIN t ON t.k = p.k WHERE (t.k = 1 OR t.k IS NULL) AND t.k <> ALL ('{}'::int[])
SELECT * FROM p LEFT JOIN t ON t.k = p.k WHERE (t.k = 1 OR t.k IS NULL) AND t.k <> ALL ('{2}'::int[])
SELECT * FROM p LEFT JOIN t ON t.k = p.k WHERE (t.k = 1 OR t.k IS NULL) AND t.k <> ALL (ARRAY[2])
SELECT * FROM p LEFT JOIN t ON t.k = p.k WHERE (t.k = 1 OR t.k IS NULL) AND t.k <> ALL (ARRAY['{2,3}'::int[]])
SELECT * FROM p LEFT JOIN t ON t.k = p.k WHERE (t.k = 1 OR t.k IS NULL) AND t.k <> ALL (ARRAY['[0:1]={2,3}'::int[]])
SELECT * FROM p LEFT JOIN t ON t.k = p.k WHERE (t.k = 1 OR t.k IS NULL) AND t.k <> ALL (ARRAY[]::int[])
SELECT * FROM p LEFT JOIN t ON t.k = p.k WHERE (t.k = 1 OR t.k IS NULL) AND NOT (t.k = ANY ('{}'::int[]))
SELECT * FROM p LEFT JOIN t ON t.k = p.k WHERE (t.k = 1 OR t.k IS NULL) AND NOT (t.k = ANY (ARRAY[]::int[]))
SELECT * FROM p LEFT JOIN t ON t.k = p.k WHERE (t.k = 1 OR t.k IS NULL) AND NOT (t.k <> ALL ('{}'::int[]))
SELECT * FROM p LEFT JOIN t ON t.k = p.k WHERE (t.k = 1 OR t.k IS NULL) AND (t.k = ANY ('{}'::int[])) IS NOT TRUE
SELECT * FROM p LEFT JOIN t ON t.k = p.k WHERE (t.k = 1 OR t.k IS NULL) AND t.k <> ALL (p.arr)
SELECT * FROM p LEFT JOIN t ON t.k = p.k WHERE (t.k = 1 OR t.k IS NULL) AND t.k <> ALL (ARRAY[p.k])
SELECT * FROM p LEFT JOIN t ON t.k = p.k WHERE (t.k = 1 OR t.k IS NULL) AND t.k <> ALL ($1::int[]) | {2}
SELECT * FROM p LEFT JOIN t ON t.k = p.k WHERE (t.k = 1 OR t.k IS NULL) AND t.k <> ALL ($1::int[]) | {}
SELECT * FROM p LEFT JOIN t ON t.k = p.k WHERE (t.k = 1 OR t.k IS NULL) AND t.k <> ALL ($1) | {2}
SELECT * FROM p LEFT JOIN t ON t.k = p.k WHERE (t.k = 1 OR t.k IS NULL) AND (t.k || ARRAY[0]) IS NOT NULL
SELECT * FROM p LEFT JOIN t ON t.k = p.k WHERE (t.k = 1 OR t.k IS NULL) AND (t.k || p.arr) IS NOT NULL
SELECT * FROM p LEFT JOIN t ON t.k = p.k WHERE (t.k = 1 OR t.k IS NULL) AND (p.arr || t.k) IS NOT NULL
SELECT * FROM p LEFT JOIN t ON t.k = p.k WHERE (t.k = 1 OR t.k IS NULL) AND (t.k || '{0}') IS NOT NULL
SELECT * FROM p LEFT JOIN t ON t.k = p.k WHERE (t.k = 1 OR t.k IS NULL) AND (t.k::text || 'x') IS NOT NULL
SELECT * FROM p LEFT JOIN t ON t.k = p.k WHERE (t.k = 1 OR t.k IS NULL) AND (t.k::text || p.tx) IS NOT NULL
SELECT * FROM p LEFT JOIN t ON t.k = p.k WHERE (t.k = 1 OR t.k IS NULL) AND (ARRAY[t.k] || 0) IS NOT NULL
SELECT * FROM p LEFT JOIN t ON t.k = p.k WHERE (t.k = 1 OR t.k IS NULL) AND (t.k || NULL::int[]) IS NOT NULL
SELECT * FROM p LEFT JOIN t ON t.k = p.k WHERE (t.k = 1 OR t.k IS NULL) AND t.k + 0 = t.k
SELECT * FROM p LEFT JOIN t ON t.k = p.k WHERE (t.k = 1 OR t.k IS NULL) AND (t.k::text || 'x') = 'x'
-- Two constants of one key, equal as its type but not as text; a sub-partition's bound refutes an OR arm
SELECT v FROM t WHERE k = '1' AND k = '01'
DELETE FROM t WHERE k = '1' AND k = '01' RETURNING v
UPDATE t SET v = v + 1 WHERE k = '1' AND k = '01' RETURNING v
SELECT v FROM t WHERE k = 1 AND k = '01'
SELECT v FROM t WHERE k = '1' AND k = '2'
SELECT v FROM t WHERE k = $1 AND k = $2 | 1;01
SELECT v FROM t WHERE k IN ($1) AND k = $2 | 1;01
SELECT v FROM t WHERE v = 1 AND v = 2
SELECT v FROM t WHERE v = '1' AND v = '01'
SELECT v FROM kn WHERE k = '1' AND k = '1.00'
DELETE FROM kn WHERE k = '1' AND k = '1.00' RETURNING v
SELECT v FROM kn WHERE k = 1 AND k = '1.0'
SELECT v FROM kn WHERE k = $1 AND k = $2 | 1;1.00
SELECT v FROM kt WHERE k = '2020-01-01' AND k = '2020-1-1'
DELETE FROM kt WHERE k = '2020-01-01' AND k = 'Jan 1 2020' RETURNING v
SELECT v FROM kt WHERE k = $1 AND k = $2 | 2020-01-01;2020-1-1
SELECT v FROM km WHERE k = '1' AND k = '01'
UPDATE km SET v = v + 1 WHERE k = '1' AND k = '01' RETURNING v
SELECT v FROM s WHERE k = 'a ' AND k = 'a'
DELETE FROM s WHERE k = 'a' AND k = 'a' RETURNING v
SELECT * FROM sp WHERE a = 1 AND (a = 2 OR k = 1)
SELECT * FROM sp WHERE a = 1 AND (k = 5 OR k IS NULL)
DELETE FROM sp WHERE a = 1 AND (a = 2 OR k = 1) RETURNING k
-- Timestamp keys, and typed literals
SELECT v FROM kt WHERE k = date '2021-01-01'
SELECT v FROM ks WHERE k = '2021-01-01 12:00'
SELECT v FROM ks WHERE k = timestamp '2021-01-01 12:00'
SELECT v FROM ks WHERE k = date '2020-01-01'
SELECT v FROM ks WHERE k = '2020-01-01 00:00'::text::timestamp
SELECT v FROM ks WHERE k = timestamptz '2020-01-01'
SELECT v FROM ks WHERE k IN ('2020-01-01', '2021-01-01 12:00')
SELECT v FROM ks WHERE k <> '2020-01-01'
SELECT v FROM ks WHERE k IS NULL
SELECT v FROM ks WHERE k = $1 | 2021-01-01 12:00
UPDATE ks SET v = 3 WHERE k = '2020-01-01'
SELECT v FROM kz WHERE k >= '2021-01-01 00:00+00'
SELECT v FROM kz WHERE k >= '2021-01-01 00:00+00' AND k < '2022-01-01 00:00+00'
SELECT v FROM kz WHERE k = '2021-01-01 01:00+02'
SELECT v FROM kz WHERE k >= timestamptz '2022-01-01 00:00+00'
SELECT v FROM kz WHERE k >= date '2022-01-01'
SELECT v FROM kz WHERE k >= timestamp '2022-01-01 00:00'
SELECT v FROM kz WHERE k >= '2022-01-01 00:00+00'::text::timestamptz
SELECT v FROM kz WHERE k = ANY ('{2021-01-01 12:00+00}')
SELECT v FROM kz WHERE k BETWEEN $1 AND $2 | 2021-02-01 00:00+00;2021-03-01 00:00+00
DELETE FROM kz WHERE k < '2020-06-01 00:00+00'
SELECT ks.v FROM ks JOIN kz ON kz.v = ks.v WHERE ks.k = '2020-01-01' AND kz.k < '2020-06-01 00:00+00'
-- `<>` prunes no range or hash level, whatever the array holds
SELECT v FROM rg WHERE k <> ALL ('{NULL}'::int[])
SELECT v FROM rg WHERE k NOT IN (5, NULL)
SELECT v FROM rg WHERE k < ALL ('{5,NULL}'::int[])
SELECT v FROM t WHERE k <> ALL ('{NULL}'::int[])
SELECT z FROM h WHERE k <> ALL ('{NULL}'::int[])
SELECT z FROM h WHERE k < ALL ('{1,NULL}'::int[])
SELECT z FROM h WHERE k = ALL ('{1,NULL}'::int[])
SELECT y FROM m WHERE a <> ALL ('{NULL}'::int[])
-- Casts of the date and time types that depend on settings are not folded
SELECT v FROM kt WHERE k = '2021-01-01 12:00+00'::timestamptz::date
SELECT v FROM kt WHERE k = '2021-01-01 12:00'::timestamp::date
SELECT v FROM kt WHERE k = '2021-01-01'::text::date
SELECT v FROM kt WHERE k = ANY (ARRAY['2021-01-01 12:00+00'::timestamptz]::date[])
SELECT v FROM kt WHERE k = ANY (ARRAY['2021-01-01', '2020-01-01']::date[])
SELECT v FROM kt WHERE k = $1::date | 2021-01-01
SELECT v FROM s WHERE k = '2021-01-01'::timestamp::text
SELECT v FROM s WHERE k = '2021-01-01 00:00+00'::timestamptz::text
SELECT v FROM s WHERE k = '2021-01-01'::date::text
SELECT v FROM s WHERE k = ANY (ARRAY['2021-01-01'::timestamp]::text[])
SELECT v FROM ks WHERE k = '2021-01-01 12:00+00'::timestamptz::timestamp
-- A date compares with a timestamp in the btree family only: it prunes no hash level
SELECT v FROM ht WHERE k = '2021-01-01'
SELECT v FROM ht WHERE k = timestamp '2021-01-01'
SELECT v FROM ht WHERE k = date '2021-01-01'
SELECT v FROM ht WHERE k = ANY ('{2021-01-01}'::date[])
SELECT v FROM ht WHERE k = ANY (ARRAY[date '2021-01-01'])
SELECT v FROM ht WHERE k IN (date '2021-01-01', date '2020-01-01')
SELECT v FROM ht WHERE k = '2021-01-01'::date::timestamp
SELECT v FROM ht WHERE k = $1::date | 2021-01-01
-- Two constants for one key: PostgreSQL restricts it by the first one only, and folds `c1 = c2`
SELECT v FROM kz WHERE k = timestamp '2021-01-01 12:00' AND k = '2021-01-01 12:00+00'
SELECT v FROM kz WHERE k = '2021-01-01 12:00+00' AND k = timestamp '2021-01-01 12:00'
SELECT v FROM kz WHERE k = date '2021-01-01' AND k = '2021-01-01 00:00+00'
SELECT v FROM kz WHERE k = '2021-01-01 00:00+00' AND k = date '2021-01-01'
SELECT v FROM kz WHERE '2021-01-01 12:00'::timestamp = k AND k IN ('2021-01-01 12:00+00')
SELECT v FROM kz WHERE k = timestamp '2021-01-01 12:00' AND k = timestamp '2021-01-01 13:00'
SELECT v FROM kz WHERE k = timestamp '2021-01-01 12:00' AND k = date '2021-01-01'
SELECT v FROM kz WHERE k = timestamp '2021-01-01 12:00' AND k = '2021-01-01 13:00+00'
SELECT v FROM kz WHERE k = timestamp '2021-01-01 12:00' AND k = '2021-01-01 12:00+00' AND k < '2022-01-01 00:00+00'
SELECT v FROM kz WHERE k = timestamp '2021-01-01' + interval '12 hours' AND k = '2021-01-01 12:00+00'
SELECT v FROM kz WHERE k = '2021-01-01 12:00+00'::text::timestamptz AND k = '2021-01-01 12:00+00'
SELECT v FROM kz WHERE k = $1 AND k = timestamp '2021-01-01 12:00' | 2021-01-01 12:00+00
SELECT v FROM kz WHERE k = timestamp '2021-01-01 12:00' AND k = $1 | 2021-01-01 12:00+00
UPDATE kz SET v = 3 WHERE k = timestamp '2021-01-01 12:00' AND k = '2021-01-01 12:00+00' RETURNING v
UPDATE kz SET v = 3 WHERE k = '2021-01-01 12:00+00' AND k = timestamp '2021-01-01 12:00' RETURNING v
DELETE FROM kz WHERE k = timestamp '2021-01-01 12:00' AND k = '2021-01-01 12:00+00' RETURNING v
SELECT v FROM ks WHERE k = timestamptz '2021-01-01 12:00+00' AND k = '2021-01-01 12:00'
SELECT v FROM ks WHERE k = '2021-01-01 12:00' AND k = timestamptz '2021-01-01 12:00+00'
SELECT v FROM ks WHERE k = date '2020-01-01' AND k = '2020-01-01'
SELECT v FROM ks WHERE k = date '2020-01-01' AND k = '2021-01-01 12:00'
SELECT v FROM ks WHERE k = '2021-01-01 12:00' AND k = date '2021-01-01'
SELECT v FROM ht WHERE k = date '2021-01-01' AND k = '2021-01-01'
SELECT v FROM ht WHERE k = '2021-01-01' AND k = date '2021-01-01'
SELECT v FROM ht WHERE k = date '2021-01-01' AND k = '2020-01-01'
SELECT v FROM ht WHERE k = timestamptz '2021-01-01 00:00+00' AND k = '2021-01-01'
DELETE FROM ht WHERE k = date '2021-01-01' AND k = '2021-01-01' RETURNING v
SELECT v FROM kt WHERE k = timestamptz '2021-01-01 00:00+00' AND k = '2021-01-01'
SELECT v FROM kt WHERE k = '2021-01-01' AND k = timestamptz '2021-01-01 00:00+00'
SELECT v FROM kt WHERE k = timestamp '2021-01-01' AND k = '2021-01-01'
SELECT v FROM kt WHERE k = date '2021-01-01' AND k = date '2020-01-01'
SELECT v FROM kt WHERE k = '2021-01-01'::text::date AND k = '2021-01-01'
SELECT kz.v FROM kz JOIN ks ON ks.v = kz.v WHERE kz.k = timestamp '2021-01-01 12:00' AND kz.k = '2021-01-01 12:00+00' AND ks.k = '2021-01-01 12:00'
-- An array has one type: an untyped literal beside a date is a date, also for a timestamp key
SELECT v FROM rs WHERE k = ANY (ARRAY['2024-01-01 13:00', date '2024-02-01'])
SELECT v FROM rs WHERE k = ANY (ARRAY[date '2024-02-01', '2024-01-01 13:00'])
SELECT v FROM rs WHERE k = ANY (ARRAY['2024-01-01 13:00', NULL::date])
SELECT v FROM rs WHERE k = ANY (ARRAY['2024-01-01 13:00', NULL, '2024-02-01'::date])
SELECT v FROM rs WHERE k = ANY (ARRAY['2024-01-01 13:00', timestamp '2024-02-01'])
SELECT v FROM rs WHERE k = ANY (ARRAY['2024-01-01 13:00', date '2024-02-01', timestamp '2024-02-02'])
SELECT v FROM rs WHERE k = ANY (ARRAY['2024-01-01 13:00', date '2024-02-01']::timestamp[])
SELECT v FROM rs WHERE k = ANY (ARRAY['2024-01-01 13:00', '2024-02-01']::date[])
SELECT v FROM rs WHERE k = ANY (ARRAY['2024-01-01 13:00', timestamptz '2024-02-01 00:00+00'])
SELECT v FROM rs WHERE k IN ('2024-01-01 13:00', date '2024-02-01')
SELECT v FROM rs WHERE k >= ALL (ARRAY['2024-01-01 13:00', date '2023-02-01'])
SELECT v FROM rs WHERE NOT (k < ANY (ARRAY['2024-01-01 13:00', date '2023-02-01']))
SELECT v FROM rs WHERE k = ANY (ARRAY['2024-01-01 13:00', $1::date]) | 2024-02-01
UPDATE rs SET v = 9 WHERE k = ANY (ARRAY['2024-01-01 13:00', date '2024-02-01']) RETURNING v
DELETE FROM rs WHERE k = ANY (ARRAY['2024-01-01 13:00', date '2024-02-01']) RETURNING v
SELECT v FROM rm WHERE k = ANY (ARRAY['2024-01-01 13:00', date '2024-02-01'])
SELECT v FROM rm WHERE k = ANY (ARRAY['2024-01-01 13:00', timestamp '2024-02-01'])
DELETE FROM rm WHERE k = ANY (ARRAY['2024-01-01 13:00', date '2024-02-01']) RETURNING v
SELECT v FROM ht WHERE k = ANY (ARRAY['2021-01-01 12:00', date '2020-01-01'])
SELECT v FROM ht WHERE k = ANY (ARRAY['2021-01-01', NULL::date])
SELECT v FROM ht WHERE k = ANY (ARRAY['2021-01-01 12:00', timestamp '2020-01-01'])
-- In a join too, a stable cast is passed over for a constant after it
SELECT kt.v FROM kt JOIN p ON p.k = kt.v WHERE kt.k = '2021-01-01'::text::date AND kt.k = '2021-01-01'
SELECT kt.v FROM kt JOIN p ON p.k = kt.v WHERE kt.k = '2021-01-01' AND kt.k = '2021-01-01'::text::date
SELECT kt.v FROM kt JOIN p ON p.k = kt.v WHERE kt.k = '2021-01-01'::text::date AND kt.k = $1 | 2021-01-01
SELECT kt.v FROM kt JOIN p ON p.k = kt.v WHERE kt.k = $1::date AND kt.k = '2020-01-01' | 2021-01-01
SELECT kt.v FROM kt JOIN p ON p.k = kt.v WHERE kt.k = '2021-01-01'::text::date
SELECT ks.v FROM ks JOIN p ON p.k = ks.v WHERE ks.k = '2020-01-01'::text::timestamp AND ks.k = '2020-01-01'
SELECT kz.v FROM kz JOIN p ON p.k = kz.v WHERE kz.k = '2021-01-01 12:00'::timestamp::timestamptz AND kz.k = '2021-01-01 12:00+00'
SELECT s.v FROM s JOIN p ON p.k = s.v WHERE s.k = '2021-01-01'::date::text AND s.k = 'a'
SELECT p.k, kt.v FROM p LEFT JOIN kt ON kt.v = p.k AND kt.k = '2021-01-01'::text::date AND kt.k = '2021-01-01'
UPDATE kt SET v = 3 FROM p WHERE p.k = kt.v AND kt.k = '2021-01-01'::text::date AND kt.k = '2021-01-01' RETURNING kt.v
DELETE FROM kt USING p WHERE p.k = kt.v AND kt.k = '2021-01-01'::text::date AND kt.k = '2021-01-01' RETURNING kt.v
-- uuid keys
SELECT v FROM ku WHERE k = 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'
SELECT v FROM ku WHERE k = 'A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11'::uuid
SELECT v FROM ku WHERE k = '{a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11}'
SELECT v FROM ku WHERE k = $1 | a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11
SELECT v FROM ku WHERE k = ANY ($1) | {a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11,c0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11}
SELECT v FROM ku WHERE k IN ('a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', 'b0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11')
SELECT v FROM ku WHERE k IN ('a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::uuid, NULL)
SELECT v FROM ku WHERE k <> 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'
SELECT v FROM ku WHERE k > 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'
SELECT v FROM ku WHERE k = 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::text::uuid
SELECT v FROM ku WHERE k = 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11' AND k = 'A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11'
SELECT v FROM ku WHERE k = 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11' AND k = 'b0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'
SELECT v FROM ku WHERE k::text = 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'
SELECT * FROM ku JOIN hu USING (k) WHERE k = 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'
SELECT * FROM ku LEFT JOIN hu ON hu.k = ku.k WHERE ku.k = $1 | b0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11
UPDATE ku SET v = 5 WHERE k = 'b0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11' RETURNING v
SELECT v FROM hu WHERE k = $1 | a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11
SELECT v FROM hu WHERE k IN ('a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', 'b0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11')
SELECT v FROM hu WHERE k IS NULL
DELETE FROM hu WHERE k = 'c0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11' RETURNING v
-- Expression keys
SELECT v FROM xl WHERE lower(k) = 'a'
SELECT v FROM xl x WHERE lower(x.k) = $1 | b
SELECT v FROM xl WHERE lower(k) IN ('a', 'q')
SELECT v FROM xl WHERE lower(k) <> 'a'
SELECT v FROM xl WHERE lower(k) IS NULL
SELECT v FROM xl WHERE lower(k) IS NOT NULL
SELECT v FROM xl WHERE k = 'a'
SELECT v FROM xl WHERE upper(k) = 'A'
SELECT v FROM xl WHERE NOT (lower(k) <> 'a') OR lower(k) = 'b'
SELECT v FROM xl WHERE lower(k) = 'a' AND lower(k) = 'b'
SELECT v FROM xl WHERE lower(k) = 'a' OR v = 3
SELECT x.v FROM xl AS x (v, k) WHERE lower(x.v) = 'a'
UPDATE xl SET v = 5 WHERE lower(k) = 'a' RETURNING v
UPDATE xl SET k = 'b' WHERE lower(k) = 'a' RETURNING v
DELETE FROM xl WHERE lower(k) = 'a' RETURNING v
SELECT xl.v FROM xl JOIN p ON p.tx = xl.k WHERE lower(xl.k) = 'a'
SELECT p.k FROM p LEFT JOIN xl ON lower(xl.k) = 'a' AND xl.k = p.tx
SELECT p.k FROM p LEFT JOIN xl ON xl.k = p.tx WHERE lower(xl.k) IS NULL
SELECT v FROM xr WHERE a + b = 5
SELECT v FROM xr WHERE (a + b) = $1 | 12
SELECT v FROM xr WHERE b + a = 5
SELECT v FROM xr WHERE a + b + 0 = 5
SELECT v FROM xr WHERE a = 1 AND b = 4
SELECT v FROM xr WHERE a + b BETWEEN 11 AND 12
SELECT v FROM xr WHERE NOT (a + b >= 10)
SELECT v FROM xr WHERE a + b = 5 OR a + b = 12
SELECT v FROM xr WHERE 10 <= a + b
SELECT v FROM xr WHERE a + b = 5::bigint
SELECT v FROM xr WHERE a + b = ANY ('{3,5}')
SELECT v FROM xr AS x (b, a) WHERE x.a + x.b = 5
DELETE FROM xr WHERE a + b < 10 RETURNING v
SELECT v FROM xh WHERE lower(k) = 'a'
SELECT v FROM xh WHERE lower(k) IS NULL
SELECT v FROM xh WHERE lower(k) > 'a'
SELECT b FROM xm WHERE a % 4 = 1
SELECT b FROM xm WHERE a % 4 = 2 AND b < 0
SELECT b FROM xm WHERE b = 1
SELECT b FROM xs WHERE a % 4 = 1
SELECT b FROM xs WHERE a % 4 = 1 AND a / 4 = 0
SELECT b FROM xs WHERE a / 4 = 3
SELECT b FROM xs WHERE a % 4 = 1 AND (a % 4 = 2 OR a / 4 = 0)
SELECT b FROM xs WHERE a % 4 = 2 OR a / 4 = 0
DELETE FROM xs WHERE a % 4 = 1 AND a / 4 = 3 RETURNING b
-- Keys that cast a domain to its base type
SELECT * FROM de WHERE k::int % 4 = 2
SELECT * FROM de WHERE k % 4 = 2
SELECT * FROM de WHERE k::int % 4 = $1 | 2
UPDATE de SET v = 9 WHERE k::int % 4 = 2
DELETE FROM de WHERE k::int % 4 = 2
SELECT * FROM t JOIN de ON t.k = de.k::int % 4 WHERE t.k = 2
SELECT * FROM dr WHERE abs(k::int) = 2
SELECT * FROM dr WHERE abs(k) = 2
SELECT * FROM dr WHERE abs(k::int) < 2
DELETE FROM dr WHERE abs(k::int) = 2
SELECT * FROM dk WHERE k::int = 2
SELECT * FROM dk WHERE k = 2
SELECT * FROM dk WHERE k::int > 1
SELECT * FROM dk WHERE k > 1
SELECT * FROM dk WHERE k::int IN (1, 2)
DELETE FROM dk WHERE k::int = 2
SELECT * FROM t JOIN dk ON t.k = dk.k WHERE t.k = 2
SELECT * FROM t JOIN dk ON t.k = dk.k::int WHERE t.k = 2
SELECT * FROM km WHERE k::int = 2
SELECT * FROM km WHERE k::int > 1
SELECT * FROM km WHERE k::int = $1 | 2
DELETE FROM km WHERE k::int = 2
SELECT * FROM t JOIN km ON t.k = km.k::int WHERE t.k = 2
SELECT * FROM dk WHERE k IS NULL
SELECT * FROM vk WHERE k = 'a'
SELECT * FROM vk WHERE k::text = 'a'
SELECT * FROM vk WHERE k::text = $1 | a
SELECT * FROM vk WHERE k::text IS NULL
DELETE FROM vk WHERE k::text = 'a'
-- Keys that cast a column to its own type, or a domain over text to text
SELECT * FROM tk WHERE k = 'a'
SELECT * FROM tk WHERE k::text = 'a'
SELECT * FROM tk WHERE k::text = $1 | a
DELETE FROM tk WHERE k = 'a'
SELECT * FROM tk WHERE k IS NULL
SELECT * FROM ck WHERE k = 'a'
SELECT * FROM ck WHERE k::varchar = 'a'
SELECT * FROM ck WHERE k::text = 'a'
SELECT * FROM ck WHERE k::varchar = $1 | a
DELETE FROM ck WHERE k = 'a'
SELECT * FROM ck WHERE k IS NULL
SELECT * FROM ik WHERE k = 1
SELECT * FROM ik WHERE k::int = 1
SELECT * FROM ik WHERE k::int = $1 | 1
DELETE FROM ik WHERE k = 1
SELECT * FROM ik WHERE k IS NULL
SELECT * FROM tl WHERE lower(k) = 'a'
SELECT * FROM tl WHERE lower(k::text) = 'a'
SELECT * FROM tl WHERE lower(k::text) = $1 | a
DELETE FROM tl WHERE lower(k) = 'a'
SELECT * FROM tl WHERE lower(k) IS NULL
SELECT * FROM cl WHERE lower(k) = 'a'
SELECT * FROM cl WHERE lower(k::varchar) = 'a'
SELECT * FROM cl WHERE lower(k::text) = 'a'
SELECT * FROM cl WHERE lower(k::varchar) = $1 | a
DELETE FROM cl WHERE lower(k) = 'a'
SELECT * FROM cl WHERE lower(k) IS NULL
SELECT * FROM ie WHERE k % 4 = 1
SELECT * FROM ie WHERE k::int % 4 = 1
SELECT * FROM ie WHERE k::int % 4 = $1 | 1
DELETE FROM ie WHERE k % 4 = 1
SELECT * FROM ie WHERE k % 4 IS NULL
SELECT * FROM xk WHERE k = 'a'
SELECT * FROM xk WHERE k::text = 'a'
SELECT * FROM xk WHERE k::text = $1 | a
DELETE FROM xk WHERE k = 'a'
SELECT * FROM xk WHERE k IS NULL
SELECT * FROM xe WHERE lower(k) = 'a'
SELECT * FROM xe WHERE lower(k::text) = 'a'
SELECT * FROM xe WHERE lower(k::text) = $1 | a
DELETE FROM xe WHERE lower(k) = 'a'
SELECT * FROM xe WHERE lower(k) IS NULL
-- Keys with a type modifier, and casts that drop it
SELECT * FROM na WHERE k = 1
SELECT * FROM na WHERE k::numeric = 1
SELECT * FROM na WHERE k::numeric(10,2) = 1
SELECT * FROM na WHERE k::numeric > 1
SELECT * FROM na WHERE k::numeric IN (1, 2)
SELECT * FROM na WHERE k::numeric IS NULL
SELECT * FROM na WHERE k::numeric = $1 | 1
DELETE FROM na WHERE k::numeric = 1
SELECT * FROM nk WHERE k = 1
SELECT * FROM nk WHERE k::numeric = 1
SELECT * FROM nk WHERE k::numeric(10,2) = 1
SELECT * FROM nk WHERE k::numeric > 1
SELECT * FROM nk WHERE k::numeric IN (1, 2)
SELECT * FROM nk WHERE k::numeric IS NULL
SELECT * FROM nk WHERE k::numeric = $1 | 1
DELETE FROM nk WHERE k::numeric = 1
SELECT * FROM ns WHERE k = 1
SELECT * FROM ns WHERE k::numeric = 1
SELECT * FROM ns WHERE k::numeric(10,2) = 1
SELECT * FROM ns WHERE k::numeric > 1
SELECT * FROM ns WHERE k::numeric IN (1, 2)
SELECT * FROM ns WHERE k::numeric IS NULL
SELECT * FROM ns WHERE k::numeric = $1 | 1
DELETE FROM ns WHERE k::numeric = 1
SELECT * FROM nm WHERE k % 4 = 1
SELECT * FROM nm WHERE k::numeric % 4 = 1
SELECT * FROM nm WHERE k::numeric(10,2) % 4 = 1
SELECT * FROM nm WHERE k % 4 IS NULL
DELETE FROM nm WHERE k::numeric % 4 = 1
SELECT * FROM no WHERE k % 4 = 1
SELECT * FROM no WHERE k::numeric % 4 = 1
SELECT * FROM no WHERE k::numeric(10,2) % 4 = 1
SELECT * FROM no WHERE k % 4 IS NULL
DELETE FROM no WHERE k::numeric % 4 = 1
SELECT * FROM va WHERE k = 'a'
SELECT * FROM va WHERE k::varchar = 'a'
SELECT * FROM va WHERE k::text = 'a'
SELECT * FROM va WHERE k::varchar(10) = 'a'
SELECT * FROM va WHERE k::varchar IS NULL
SELECT * FROM vb WHERE k = 'a'
SELECT * FROM vb WHERE k::varchar = 'a'
SELECT * FROM vb WHERE k::text = 'a'
SELECT * FROM vb WHERE k::varchar(10) = 'a'
SELECT * FROM vb WHERE k::varchar IS NULL
SELECT * FROM vc WHERE k = 'a'
SELECT * FROM vc WHERE k::varchar = 'a'
SELECT * FROM vc WHERE k::text = 'a'
SELECT * FROM vc WHERE k::varchar(10) = 'a'
SELECT * FROM vc WHERE k::varchar IS NULL
SELECT * FROM ve WHERE lower(k) = 'a'
SELECT * FROM ve WHERE lower(k::varchar) = 'a'
SELECT * FROM ve WHERE lower(k::text) = 'a'
SELECT * FROM vf WHERE lower(k) = 'a'
SELECT * FROM vf WHERE lower(k::varchar) = 'a'
SELECT * FROM vf WHERE lower(k::text) = 'a'
SELECT * FROM vg WHERE coalesce(k, 'a') = 'b'
SELECT * FROM vg WHERE coalesce(k::varchar, 'a') = 'b'
SELECT * FROM vg WHERE coalesce(k::text, 'a') = 'b'
SELECT * FROM vh WHERE coalesce(k, 'a') = 'b'
SELECT * FROM vh WHERE coalesce(k::varchar, 'a') = 'b'
SELECT * FROM vh WHERE coalesce(k::text, 'a') = 'b'
SELECT * FROM di WHERE (k IS NULL)::int = 1
SELECT * FROM di WHERE (k::int IS NULL)::int = 1
SELECT * FROM na FULL JOIN nb USING (k) WHERE k = 1
SELECT * FROM na LEFT JOIN nb USING (k) WHERE k = 1
SELECT * FROM na RIGHT JOIN nb USING (k) WHERE k = 1
SELECT * FROM na JOIN nb USING (k) WHERE k = 1
SELECT * FROM na FULL JOIN nb ON na.k = nb.k WHERE COALESCE(na.k, nb.k) = 1
SELECT * FROM na LEFT JOIN nb ON na.k = nb.k WHERE na.k::numeric = 1
SELECT * FROM na JOIN nb ON na.k = nb.k WHERE na.k::numeric = 1
SELECT * FROM nb FULL JOIN na USING (k) WHERE k = 1
SELECT * FROM nb LEFT JOIN na USING (k) WHERE k = 1
SELECT * FROM nb RIGHT JOIN na USING (k) WHERE k = 1
SELECT * FROM nb JOIN na USING (k) WHERE k = 1
SELECT * FROM nb FULL JOIN na ON nb.k = na.k WHERE COALESCE(nb.k, na.k) = 1
SELECT * FROM nb LEFT JOIN na ON nb.k = na.k WHERE nb.k::numeric = 1
SELECT * FROM nb JOIN na ON nb.k = na.k WHERE nb.k::numeric = 1
SELECT * FROM na FULL JOIN nc USING (k) WHERE k = 1
SELECT * FROM na LEFT JOIN nc USING (k) WHERE k = 1
SELECT * FROM na RIGHT JOIN nc USING (k) WHERE k = 1
SELECT * FROM na JOIN nc USING (k) WHERE k = 1
SELECT * FROM na FULL JOIN nc ON na.k = nc.k WHERE COALESCE(na.k, nc.k) = 1
SELECT * FROM na LEFT JOIN nc ON na.k = nc.k WHERE na.k::numeric = 1
SELECT * FROM na JOIN nc ON na.k = nc.k WHERE na.k::numeric = 1
SELECT * FROM na FULL JOIN ne USING (k) WHERE k = 1
SELECT * FROM na LEFT JOIN ne USING (k) WHERE k = 1
SELECT * FROM na RIGHT JOIN ne USING (k) WHERE k = 1
SELECT * FROM na JOIN ne USING (k) WHERE k = 1
SELECT * FROM na FULL JOIN ne ON na.k = ne.k WHERE COALESCE(na.k, ne.k) = 1
SELECT * FROM na LEFT JOIN ne ON na.k = ne.k WHERE na.k::numeric = 1
SELECT * FROM na JOIN ne ON na.k = ne.k WHERE na.k::numeric = 1
SELECT * FROM na FULL JOIN nb ON na.k = nb.k WHERE COALESCE(na.k::numeric, nb.k) = 1
SELECT * FROM na FULL JOIN nb ON na.k::numeric = nb.k WHERE COALESCE(na.k::numeric, nb.k) = 1
SELECT * FROM na FULL JOIN nb ON na.k::numeric = nb.k WHERE COALESCE(na.k, nb.k) = 1
SELECT * FROM (na FULL JOIN ne USING (k)) FULL JOIN nb USING (k) WHERE k = 1
SELECT * FROM (na FULL JOIN ne USING (k)) LEFT JOIN nb USING (k) WHERE k = 1
SELECT * FROM nb FULL JOIN (na FULL JOIN ne USING (k)) USING (k) WHERE k = 1
SELECT * FROM (na JOIN nb USING (k)) FULL JOIN ne USING (k) WHERE k = 1
SELECT * FROM (na LEFT JOIN nb USING (k)) LEFT JOIN ne USING (k) WHERE k = 1
SELECT * FROM s FULL JOIN va USING (k) WHERE k = 'a'
SELECT * FROM va FULL JOIN v USING (k) WHERE k = 'a'
SELECT * FROM va LEFT JOIN v USING (k) WHERE k = 'a'
SELECT * FROM va LEFT JOIN v ON va.k = v.k WHERE va.k::varchar = 'a'
SELECT * FROM v JOIN va USING (k) WHERE k = 'a'
-- Other casts found by comparing generated keys and conditions
SELECT * FROM t FULL JOIN b ON t.k = b.k WHERE COALESCE(t.k, b.k) = 2
SELECT * FROM b FULL JOIN t ON b.k = t.k WHERE COALESCE(b.k, t.k) = 2
SELECT * FROM km FULL JOIN b ON km.k = b.k WHERE COALESCE(km.k, b.k) = 2
SELECT * FROM t FULL JOIN km ON t.k = km.k WHERE COALESCE(t.k, km.k) = 2
SELECT * FROM t JOIN na USING (k) WHERE k = 1
SELECT * FROM km JOIN na USING (k) WHERE k = 1
SELECT * FROM na JOIN t USING (k) WHERE k = 1
SELECT * FROM s WHERE k::varchar = 'a'
SELECT * FROM s WHERE k::varchar IS NULL
SELECT * FROM tl WHERE lower(k::varchar) = 'a'
SELECT * FROM s LEFT JOIN v ON s.k = v.k WHERE s.k::varchar = 'a'
SELECT * FROM dc WHERE coalesce(k, 'b') = 'a'
SELECT * FROM dc WHERE coalesce(k::text, 'b') = 'a'
SELECT * FROM tv WHERE k::varchar = 'a'
SELECT * FROM tv WHERE k = 'a'
-- Casts within expressions: the type the column is taken as decides
SELECT * FROM ya WHERE floor(k) = 2
SELECT * FROM ya WHERE floor(k::int) = 2
SELECT * FROM ya WHERE floor(k::int::int4) = 2
DELETE FROM ya WHERE floor(k) = 2
SELECT * FROM ya WHERE floor(k::int) = $1 | 2
SELECT * FROM t JOIN ya ON t.k = floor(ya.k) WHERE t.k = 2
SELECT * FROM yb WHERE floor(k) = 2
SELECT * FROM yb WHERE floor(k::int) = 2
SELECT * FROM yc WHERE k * 1.0 = 2
SELECT * FROM yc WHERE k::int * 1.0 = 2
SELECT * FROM yd WHERE k % 4::bigint = 2
SELECT * FROM yd WHERE k::int % 4::bigint = 2
SELECT * FROM ye WHERE k::bigint = 2
SELECT * FROM ye WHERE k::int::bigint = 2
SELECT * FROM yf WHERE nullif(k, '') = 'a'
SELECT * FROM yf WHERE nullif(k::text, '') = 'a'
SELECT * FROM yf WHERE nullif(k::varchar, '') = 'a'
UPDATE yf SET v = 9 WHERE nullif(k, '') = 'a'
SELECT * FROM yf WHERE nullif(k, '') IS NULL
SELECT * FROM yg WHERE coalesce(t, k) = 'a'
SELECT * FROM yg WHERE coalesce(t, k::text) = 'a'
SELECT * FROM yg WHERE coalesce(k, t) = 'a'
SELECT * FROM yh WHERE greatest(t, k) = 'a'
SELECT * FROM yh WHERE greatest(t, k::text) = 'a'
SELECT * FROM yi WHERE coalesce(k, u) = 'a'
SELECT * FROM yi WHERE coalesce(k::text, u) = 'a'
SELECT * FROM yi WHERE coalesce(k, u::text) = 'a'
SELECT * FROM yi WHERE coalesce(k::text, u::text) = 'a'
SELECT * FROM yj WHERE num_nulls(k, u) = 1
SELECT * FROM yj WHERE num_nulls(k::text, u) = 1
SELECT * FROM yk WHERE k COLLATE "C" = 'a'
SELECT * FROM yk WHERE k::text COLLATE "C" = 'a'
SELECT * FROM yl WHERE k COLLATE "C" = 'a'
SELECT * FROM yl WHERE k::text COLLATE "C" = 'a'
SELECT * FROM ym WHERE (CASE WHEN v > 0 THEN k END) = 'a'
SELECT * FROM ym WHERE (CASE WHEN v > 0 THEN k::text END) = 'a'
SELECT * FROM yn WHERE nullif(k, c) = 'a'
SELECT * FROM yn WHERE nullif(k::text, c) = 'a'
SELECT * FROM yn WHERE nullif(k::varchar, c) = 'a'
SELECT * FROM yo WHERE k::int = 2
SELECT * FROM yo WHERE k::text::int = 2
SELECT * FROM yp WHERE coalesce(k, 9) = 2
SELECT * FROM yp WHERE coalesce(k::int, 9) = 2
-- Keys that are an AND or OR: whole as an operand of =ANY, IN with several values, <, <=, >, >= and BETWEEN,
-- taken apart as a condition, = and <> with a constant and IN with one value included
SELECT * FROM za WHERE (a > 1 AND b > 1) = ANY ('{t}')
SELECT * FROM za WHERE (a > 1 AND b > 1) = ANY (ARRAY[true])
SELECT * FROM za WHERE (a > 1 AND b > 1) = ANY ($1) | {t}
SELECT * FROM za WHERE (a > 1 AND b > 1) = ANY ('{t,f}')
SELECT * FROM za WHERE (a > 1 AND b > 1) <> ALL ('{t}')
SELECT * FROM za WHERE NOT (a > 1 AND b > 1) = ANY ('{t}')
SELECT * FROM za WHERE (a > 1 AND b > 1) IN (true, true)
SELECT * FROM za WHERE (a > 1 AND b > 1) IN (true, false)
SELECT * FROM za WHERE (a > 1 AND b > 1) NOT IN (true, true)
SELECT * FROM za WHERE (a > 1 AND b > 1) IN (true, NULL)
SELECT * FROM za WHERE (a > 1 AND b > 1) > false
SELECT * FROM za WHERE (a > 1 AND b > 1) >= true
SELECT * FROM za WHERE (a > 1 AND b > 1) < true
SELECT * FROM za WHERE (a > 1 AND b > 1) <= false
SELECT * FROM za WHERE false < (a > 1 AND b > 1)
SELECT * FROM za WHERE true > (a > 1 AND b > 1)
SELECT * FROM za WHERE NOT (a > 1 AND b > 1) > false
SELECT * FROM za WHERE (a > 1 AND b > 1) > $1 | f
SELECT * FROM za WHERE (a > 1 AND b > 1) BETWEEN true AND true
SELECT * FROM za WHERE (a > 1 AND b > 1) NOT BETWEEN true AND true
SELECT * FROM za WHERE (a > 1 AND b > 1) BETWEEN SYMMETRIC true AND false
SELECT * FROM za WHERE (a > 1 AND b > 1) IS NULL AND (a > 1 AND b > 1) > false
SELECT * FROM za WHERE (a > 1 AND b > 1)
SELECT * FROM za WHERE NOT (a > 1 AND b > 1)
SELECT * FROM za WHERE (a > 1 AND b > 1) = true
SELECT * FROM za WHERE (a > 1 AND b > 1) = false
SELECT * FROM za WHERE (a > 1 AND b > 1) <> true
SELECT * FROM za WHERE true = (a > 1 AND b > 1)
SELECT * FROM za WHERE (a > 1 AND b > 1) = $1 | t
SELECT * FROM za WHERE (a > 1 AND b > 1) IN (true)
SELECT * FROM za WHERE (a > 1 AND b > 1) NOT IN (true)
SELECT * FROM za WHERE (a > 1 AND b > 1) IS TRUE
SELECT * FROM za WHERE (a > 1 AND b > 1) IS NOT TRUE
SELECT * FROM za WHERE (a > 1 AND b > 1) IS FALSE
SELECT * FROM za WHERE (a > 1 AND b > 1) IS NULL
SELECT * FROM za WHERE (a > 1 AND b > 1) IS NOT NULL
SELECT * FROM za WHERE (a > 1 AND b > 1) IS UNKNOWN
SELECT * FROM za WHERE (a > 1 AND b > 1) IS NOT UNKNOWN
SELECT * FROM za WHERE (a > 1 AND b > 1) = NULL
SELECT * FROM za WHERE (a > 1 AND b > 1) IS NOT DISTINCT FROM true
SELECT * FROM za WHERE (a > 1 AND b > 1) IN (true) AND (a > 1 AND b > 1) >= true
SELECT * FROM za WHERE (a > 1 AND b > 1) = ANY ('{t}') OR (a > 1 AND b > 1) IS NULL
DELETE FROM za WHERE (a > 1 AND b > 1) = ANY ('{t}')
UPDATE za SET b = b WHERE (a > 1 AND b > 1) > false
SELECT * FROM zo WHERE (a > 1 OR b > 1) = ANY ('{t}')
SELECT * FROM zo WHERE (a > 1 OR b > 1) = ANY (ARRAY[true])
SELECT * FROM zo WHERE (a > 1 OR b > 1) = ANY ($1) | {t}
SELECT * FROM zo WHERE (a > 1 OR b > 1) = ANY ('{t,f}')
SELECT * FROM zo WHERE (a > 1 OR b > 1) <> ALL ('{t}')
SELECT * FROM zo WHERE NOT (a > 1 OR b > 1) = ANY ('{t}')
SELECT * FROM zo WHERE (a > 1 OR b > 1) IN (true, true)
SELECT * FROM zo WHERE (a > 1 OR b > 1) IN (true, false)
SELECT * FROM zo WHERE (a > 1 OR b > 1) NOT IN (true, true)
SELECT * FROM zo WHERE (a > 1 OR b > 1) IN (true, NULL)
SELECT * FROM zo WHERE (a > 1 OR b > 1) > false
SELECT * FROM zo WHERE (a > 1 OR b > 1) >= true
SELECT * FROM zo WHERE (a > 1 OR b > 1) < true
SELECT * FROM zo WHERE (a > 1 OR b > 1) <= false
SELECT * FROM zo WHERE false < (a > 1 OR b > 1)
SELECT * FROM zo WHERE true > (a > 1 OR b > 1)
SELECT * FROM zo WHERE NOT (a > 1 OR b > 1) > false
SELECT * FROM zo WHERE (a > 1 OR b > 1) > $1 | f
SELECT * FROM zo WHERE (a > 1 OR b > 1) BETWEEN true AND true
SELECT * FROM zo WHERE (a > 1 OR b > 1) NOT BETWEEN true AND true
SELECT * FROM zo WHERE (a > 1 OR b > 1) BETWEEN SYMMETRIC true AND false
SELECT * FROM zo WHERE (a > 1 OR b > 1) IS NULL AND (a > 1 OR b > 1) > false
SELECT * FROM zo WHERE (a > 1 OR b > 1)
SELECT * FROM zo WHERE NOT (a > 1 OR b > 1)
SELECT * FROM zo WHERE (a > 1 OR b > 1) = true
SELECT * FROM zo WHERE (a > 1 OR b > 1) = false
SELECT * FROM zo WHERE (a > 1 OR b > 1) <> true
SELECT * FROM zo WHERE true = (a > 1 OR b > 1)
SELECT * FROM zo WHERE (a > 1 OR b > 1) = $1 | t
SELECT * FROM zo WHERE (a > 1 OR b > 1) IN (true)
SELECT * FROM zo WHERE (a > 1 OR b > 1) NOT IN (true)
SELECT * FROM zo WHERE (a > 1 OR b > 1) IS TRUE
SELECT * FROM zo WHERE (a > 1 OR b > 1) IS NOT TRUE
SELECT * FROM zo WHERE (a > 1 OR b > 1) IS FALSE
SELECT * FROM zo WHERE (a > 1 OR b > 1) IS NULL
SELECT * FROM zo WHERE (a > 1 OR b > 1) IS NOT NULL
SELECT * FROM zo WHERE (a > 1 OR b > 1) IS UNKNOWN
SELECT * FROM zo WHERE (a > 1 OR b > 1) IS NOT UNKNOWN
SELECT * FROM zo WHERE (a > 1 OR b > 1) = NULL
SELECT * FROM zo WHERE (a > 1 OR b > 1) IS NOT DISTINCT FROM true
SELECT * FROM zo WHERE (a > 1 OR b > 1) IN (true) AND (a > 1 OR b > 1) >= true
SELECT * FROM zo WHERE (a > 1 OR b > 1) = ANY ('{t}') OR (a > 1 OR b > 1) IS NULL
DELETE FROM zo WHERE (a > 1 OR b > 1) = ANY ('{t}')
UPDATE zo SET b = b WHERE (a > 1 OR b > 1) > false
SELECT * FROM zr WHERE (a > 1 AND b > 1) = ANY ('{t}')
SELECT * FROM zr WHERE (a > 1 AND b > 1) IN (true, true)
SELECT * FROM zr WHERE (a > 1 AND b > 1) > false
SELECT * FROM zr WHERE (a > 1 AND b > 1) < true
SELECT * FROM zr WHERE (a > 1 AND b > 1) BETWEEN true AND true
SELECT * FROM zr WHERE (a > 1 AND b > 1) = true
SELECT * FROM zr WHERE (a > 1 AND b > 1) IN (true)
SELECT * FROM zr WHERE (a > 1 AND b > 1) IS TRUE
SELECT * FROM zr WHERE (a > 1 AND b > 1) IS NULL
DELETE FROM zr WHERE (a > 1 AND b > 1) = ANY ('{t}')
UPDATE zr SET b = b WHERE (a > 1 AND b > 1) > false
SELECT * FROM zm WHERE (a > 1 OR b > 1) = ANY ('{t}')
SELECT * FROM zm WHERE (a > 1 OR b > 1) IN (true, true)
SELECT * FROM zm WHERE (a > 1 OR b > 1) > false
SELECT * FROM zm WHERE (a > 1 OR b > 1) < true
SELECT * FROM zm WHERE (a > 1 OR b > 1) BETWEEN true AND true
SELECT * FROM zm WHERE (a > 1 OR b > 1) = true
SELECT * FROM zm WHERE (a > 1 OR b > 1) IN (true)
SELECT * FROM zm WHERE (a > 1 OR b > 1) IS TRUE
SELECT * FROM zm WHERE (a > 1 OR b > 1) IS NULL
DELETE FROM zm WHERE (a > 1 OR b > 1) = ANY ('{t}')
UPDATE zm SET b = b WHERE (a > 1 OR b > 1) > false
SELECT * FROM za x JOIN zo y ON (x.a > 1 AND x.b > 1) = (y.a > 1 OR y.b > 1) WHERE (x.a > 1 AND x.b > 1) = true
SELECT * FROM za x JOIN zo y ON (x.a > 1 AND x.b > 1) = (y.a > 1 OR y.b > 1) WHERE (x.a > 1 AND x.b > 1) = ANY ('{t}')
SELECT * FROM za x JOIN zo y ON x.a = y.a WHERE (x.a > 1 AND x.b > 1) >= true AND (y.a > 1 OR y.b > 1) IN (true, true)
