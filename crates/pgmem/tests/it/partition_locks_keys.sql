-- Statements of partition_locks_match_postgres_on_key_types (partition_pruning_oracle.rs), on the KEYS
-- tables. ` | ` then the values bound to $1, $2, ...
-- Immutable functions and operators of constants
SELECT v FROM tx WHERE k = lower('A')
SELECT v FROM tx WHERE k = lower($1) | B
SELECT v FROM tx WHERE k = 'a' || ''
SELECT v FROM tx WHERE k = $1 || $2 | a;
SELECT v FROM tx WHERE k = coalesce(NULL, 'b')
SELECT v FROM tx WHERE k = coalesce($1, 'b') | a
SELECT v FROM tx WHERE k = nullif('a', 'a')
SELECT v FROM tx WHERE k = chr(96 + 1)
SELECT v FROM tx WHERE k = CASE WHEN 1 = 1 THEN 'a' ELSE 'b' END
SELECT v FROM tx WHERE k = ANY (string_to_array('a,q', ','))
SELECT v FROM tx WHERE k = ANY (string_to_array($1, ',')) | a,b
SELECT v FROM tx WHERE k IN (lower('A'), upper('b'))
SELECT v FROM tx WHERE k = substr('xa', 2)
SELECT v FROM tx WHERE k = concat('a', '')
SELECT v FROM tx WHERE k = left('abc', length('a'))
SELECT v FROM tx WHERE k = replace('xa', 'x', '')
SELECT v FROM tx WHERE k = to_char(1, '9')
SELECT v FROM tx WHERE k = lower(v::text)
SELECT v FROM tx WHERE k = current_setting('server_encoding')
SELECT v FROM tx WHERE k = 'a' AND 'x' LIKE 'y%'
SELECT v FROM tx WHERE k = 'a' OR 'x' LIKE 'y%'
SELECT v FROM tx WHERE k = 'a' AND length('abc') = 3
SELECT v FROM tx WHERE k = (SELECT lower('A'))
SELECT v FROM tx WHERE k = 1::text
SELECT v FROM tx WHERE k = 'a' || '2024-01-01'::date
SELECT v FROM tx WHERE k = 'a'::char(3)
SELECT v FROM tx WHERE k = 'a' COLLATE "de-x-icu"
SELECT v FROM vc WHERE k = lower('A')
SELECT v FROM vc WHERE k::text = 'a'
SELECT v FROM vc WHERE (k::text) IN ('a', 'b')
SELECT v FROM vc x WHERE x.k::text = ANY ($1) | {a}
SELECT v FROM vc WHERE k::char(3) = 'a'
SELECT v FROM i WHERE k = abs(-1)
SELECT v FROM i WHERE k = 5 / 3
SELECT v FROM i WHERE k = 5 % $1 | 3
SELECT v FROM i WHERE k = greatest(1, 2)
SELECT v FROM i WHERE k = (1.6)::int
SELECT v FROM i WHERE k = mod($1, 4) | 9
SELECT v FROM i WHERE k = 1.0
SELECT v FROM i WHERE k = 1 / 0
SELECT v FROM i WHERE k = 1 AND v = 1 / 0
SELECT v FROM i WHERE false AND k = 1 / 0
SELECT v FROM i WHERE 1 IN (2, 3)
SELECT v FROM i WHERE k = (ARRAY[1, 2])[2]
SELECT v FROM i WHERE k = length('ab') AND v > 0
SELECT v FROM i WHERE k = floor(random())::int + 1
SELECT v FROM i WHERE k = my_one()
UPDATE i SET v = v + 1 WHERE k = abs(-2) RETURNING v
DELETE FROM i WHERE k IN (abs(-2), 5 / 3) RETURNING v
SELECT * FROM i JOIN j USING (k) WHERE i.k = abs(-2)
SELECT * FROM i LEFT JOIN j ON j.k = i.k WHERE i.k = length('a')
SELECT v FROM dt WHERE k = date '2023-12-31' + 1
SELECT v FROM dt WHERE k = make_date(2025, 1, 1)
SELECT v FROM dt WHERE k = current_date
SELECT v FROM dt WHERE k = date_trunc('year', date '2024-05-01')::date
SELECT v FROM dt WHERE k = (date '2024-05-01' - interval '1 month')::date
SELECT v FROM i WHERE k = date_part('month', date '2024-01-05')
SELECT v FROM i WHERE k = extract(month FROM date '2024-01-05')::int
SELECT v FROM i WHERE k = extract(month FROM timestamp '2024-01-05')::int
SELECT v FROM hi WHERE k = abs(-3)
SELECT v FROM hi WHERE k IN (7 / 2, 9 / 2)
SELECT v FROM m2 WHERE a = abs(-1) AND b = lower('N')
SELECT v FROM m2 WHERE a = abs(-1) AND b > lower('N')
SELECT v FROM m2 WHERE a <= 5 / 2
SELECT * FROM i JOIN hi ON i.k = hi.k WHERE false AND i.k = 1 / 0
SELECT * FROM i JOIN hi ON i.k = hi.k WHERE i.k = nullif(1, 1)
SELECT * FROM i JOIN hi ON i.k = hi.k WHERE i.k = abs(-1) AND 1 IN (2, 3)
SELECT * FROM tx JOIN vc ON tx.k = vc.k WHERE vc.k::text = 'b'
SELECT * FROM tx JOIN vc ON tx.k = vc.k WHERE vc.k = upper('B')
-- Boolean keys
SELECT v FROM b WHERE k
SELECT v FROM b WHERE NOT k
SELECT v FROM b x WHERE x.k
SELECT v FROM b WHERE k = true
SELECT v FROM b WHERE k = 'f'
SELECT v FROM b WHERE k = $1 | t
SELECT v FROM b WHERE k <> true
SELECT v FROM b WHERE NOT (k = false)
SELECT v FROM b WHERE k IS TRUE
SELECT v FROM b WHERE k IS NOT TRUE
SELECT v FROM b WHERE NOT (k IS TRUE)
SELECT v FROM b WHERE k IS FALSE
SELECT v FROM b WHERE k IS NOT FALSE
SELECT v FROM b WHERE k IS UNKNOWN
SELECT v FROM b WHERE k IS NOT UNKNOWN
SELECT v FROM b WHERE k IS NULL
SELECT v FROM b WHERE k IS NOT NULL
SELECT v FROM b WHERE k AND NOT k
SELECT v FROM b WHERE k OR NOT k
SELECT v FROM b WHERE k AND k IS NULL
SELECT v FROM b WHERE k AND v = 1
SELECT v FROM b WHERE k OR v = 1
SELECT v FROM b WHERE k IN (true, false)
SELECT v FROM b WHERE k IN (true)
SELECT v FROM b WHERE k NOT IN (true, NULL)
SELECT v FROM b WHERE k < true
SELECT v FROM b WHERE k >= false
SELECT v FROM b WHERE k = (1 = 1)
SELECT v FROM b WHERE k = ANY ('{t}')
UPDATE b SET v = 9 WHERE NOT k RETURNING v
UPDATE b SET k = false WHERE k RETURNING v
DELETE FROM b WHERE k IS NOT TRUE RETURNING v
SELECT * FROM b JOIN bd USING (k) WHERE b.k
SELECT * FROM b JOIN bd ON b.k = bd.k WHERE b.k = true
SELECT * FROM b LEFT JOIN bd ON b.k = bd.k WHERE bd.k
SELECT * FROM b LEFT JOIN bd ON b.k = bd.k WHERE bd.k IS TRUE
SELECT * FROM b LEFT JOIN bd ON b.k = bd.k WHERE bd.k IS NOT TRUE
SELECT v FROM bd WHERE k
SELECT v FROM bd WHERE NOT k
SELECT v FROM bd WHERE k <> true
SELECT v FROM bd WHERE k IS NOT TRUE
SELECT v FROM bd WHERE k <> ALL ('{t}')
SELECT v FROM bd WHERE k IS UNKNOWN AND k
SELECT v FROM bd WHERE k IS NULL AND k IS NOT UNKNOWN
SELECT * FROM b LEFT JOIN bd ON b.k = bd.k WHERE NOT (bd.k IS NOT FALSE)
SELECT * FROM b JOIN bd ON b.k = bd.k WHERE b.k = (NULL OR 1 = 2)
SELECT v FROM bh WHERE k
SELECT v FROM bh WHERE NOT k
SELECT v FROM bh WHERE k IS NOT TRUE
SELECT v FROM bh WHERE k IS UNKNOWN
SELECT v FROM br WHERE k
SELECT v FROM br WHERE k AND n = 1
SELECT v FROM br WHERE NOT k AND n > 5
SELECT v FROM br WHERE k IS NOT FALSE AND n = 1
SELECT a FROM bx WHERE a > 5
SELECT a FROM bx WHERE NOT (a > 5)
SELECT a FROM bx WHERE (a > 5) IS TRUE
SELECT a FROM bx WHERE (a > 5) = false
SELECT a FROM bx WHERE a <= 5
-- Double precision keys
SELECT v FROM f WHERE k = 1
SELECT v FROM f WHERE k = 2.5
SELECT v FROM f WHERE k = '2.5'
SELECT v FROM f WHERE k = -0.0
SELECT v FROM f WHERE k = $1 | 2.5
SELECT v FROM f WHERE k = 1::bigint
SELECT v FROM f WHERE k = 2.5::real
SELECT v FROM f WHERE k IN (1, 2.5)
SELECT v FROM f WHERE k NOT IN (1, 2.5)
SELECT v FROM f WHERE k <> 1
SELECT v FROM f WHERE k = ANY ($1) | {1,2.5}
SELECT v FROM f WHERE k = ANY (ARRAY[1, 2])
SELECT v FROM f WHERE k = sqrt(1)
SELECT v FROM f WHERE k = 'NaN'
SELECT v FROM f WHERE k IS NULL
SELECT v FROM fr WHERE k < 1.5
SELECT v FROM fr WHERE k > $1 | 1.5
SELECT v FROM fr WHERE k BETWEEN 2 AND 3
SELECT v FROM fr WHERE k = 1e300
SELECT v FROM fr WHERE k = 0.1 + 0.2
DELETE FROM fr WHERE k >= 10 RETURNING v
SELECT * FROM f JOIN fr USING (k) WHERE k = 1
-- Character keys
SELECT v FROM c WHERE k = 'a'
SELECT v FROM c WHERE k = 'a     '
SELECT v FROM c WHERE k = $1 | a
SELECT v FROM c WHERE k = 'a'::text
SELECT v FROM c WHERE k = 'a'::varchar
SELECT v FROM c WHERE k = 'a'::char(5)
SELECT v FROM c WHERE k = 'abcd'
SELECT v FROM c WHERE k = lower('A')
SELECT v FROM c WHERE k = $1::text | a
SELECT v FROM c WHERE k = $1::bpchar | a
SELECT v FROM c WHERE k = NULL::text
SELECT v FROM c WHERE k IN ('a', 'b')
SELECT v FROM c WHERE k IN ('a'::text, 'b')
SELECT v FROM c WHERE k IN ('a'::text)
SELECT v FROM c WHERE k IN (lower('A'), 'b')
SELECT v FROM c WHERE k NOT IN ('a', 'b')
SELECT v FROM c WHERE k = ANY (ARRAY['a', 'b'])
SELECT v FROM c WHERE k = ANY ('{a,b}')
SELECT v FROM c WHERE k = ANY ($1) | {a,b}
SELECT v FROM c WHERE k = ANY (ARRAY['a', 'b']::bpchar[])
SELECT v FROM c WHERE k = ANY (ARRAY['a', 'b']::text[])
SELECT v FROM c WHERE k <> 'a'
SELECT v FROM c WHERE k > 'a'
SELECT v FROM c WHERE k::text = 'a'
SELECT v FROM c WHERE k = 'a' AND k = 'b'
SELECT v FROM c WHERE k = 'a' AND k = 'a '
UPDATE c SET v = 5 WHERE k = 'b ' RETURNING v
SELECT * FROM c JOIN ch USING (k) WHERE k = 'a'
SELECT * FROM c JOIN tx ON c.k = tx.k WHERE tx.k = 'a'
SELECT v FROM cr WHERE k < 'm'
SELECT v FROM cr WHERE k >= 'm '
SELECT v FROM cr WHERE k = 'm'
SELECT v FROM cr WHERE k = E'm\t'
SELECT v FROM ch WHERE k = 'a'
SELECT v FROM ch WHERE k = 'a    '
SELECT v FROM ch WHERE k = 'a'::text
-- Collations
SELECT v FROM co WHERE k = 'b'
SELECT v FROM co WHERE k >= 'n'
SELECT v FROM co WHERE k = $1 | b
SELECT v FROM co WHERE k = lower('B')
SELECT v FROM co WHERE k = 'b' COLLATE "de-x-icu"
SELECT v FROM co WHERE k IN ('b', 'c')
SELECT v FROM de WHERE k < 'b'
SELECT v FROM de WHERE k = 'B'
SELECT v FROM de WHERE k BETWEEN 'A' AND 'a'
SELECT v FROM de WHERE k < 'b' COLLATE "C"
SELECT v FROM ck WHERE k = 'a'
SELECT v FROM ck WHERE k COLLATE "C" = 'a'
SELECT v FROM ck WHERE k COLLATE "de-x-icu" = 'a'
SELECT v FROM ck WHERE k COLLATE "C" IN ('a', 'b')
SELECT v FROM ck WHERE k IS NULL
SELECT v FROM lc WHERE lower(k) = 'a'
SELECT * FROM co JOIN tx ON co.k = tx.k WHERE tx.k = 'b'
SELECT * FROM co JOIN tx ON co.k = tx.k WHERE co.k = 'b'
SELECT * FROM co JOIN co y ON co.k = y.k WHERE co.k = 'b'
SELECT * FROM co LEFT JOIN tx ON co.k = tx.k WHERE co.k = 'b'
SELECT * FROM tx LEFT JOIN co ON co.k = tx.k WHERE tx.k = 'b'
SELECT * FROM co JOIN tx USING (k) WHERE k = 'b'
SELECT * FROM co FULL JOIN tx USING (k) WHERE k = 'b'
SELECT * FROM co JOIN i ON i.v = co.v JOIN tx ON tx.k = co.k WHERE co.k = 'b' AND i.k = 1
-- Casts to text in key expressions
SELECT v FROM lv WHERE lower(k) = 'a'
SELECT v FROM lv WHERE lower(k::text) = 'a'
SELECT v FROM lv WHERE lower(k::text) = lower('B')
SELECT v FROM lv WHERE lower(k::char(3)) = 'a'
SELECT v FROM lx WHERE lower(k) = 'a'
SELECT v FROM lx l WHERE lower(l.k::text) = 'a'
-- Two constants that differ, written with a type or computed, hold for no row
SELECT v FROM f WHERE k = 0::float8 AND k = 1::float8
SELECT v FROM f WHERE k = 1::float8 AND k = 1
SELECT v FROM f WHERE k = 0 AND k = 0.5 + 0.5
SELECT v FROM f WHERE k = 0::int AND k = 1::numeric
SELECT v FROM f WHERE k = $1::float8 AND k = 1 | 0
SELECT v FROM f WHERE k = 0::float8 AND k = NULL::float8
SELECT v FROM f WHERE k = 0::float8 AND k = '1'::text::float8
SELECT f.v FROM f JOIN i ON i.v = f.v WHERE f.k = 0::float8 AND f.k = 1::float8
UPDATE f SET v = 3 WHERE k = 0::float8 AND k = 1::float8
DELETE FROM f WHERE k = 0::float8 AND k = 1::float8
SELECT v FROM dt WHERE k = date '2024-01-05' AND k = date '2024-02-05'
SELECT v FROM dt WHERE k = '2024-01-05'::date AND k = '2024-01-05'
SELECT v FROM c WHERE k = 'y'::char(3) AND k = 'z'::char(3)
SELECT v FROM c WHERE k = 'a'::char(3) AND k = 'a'
SELECT v FROM c WHERE k = 'y'::text AND k = 'z'::text
SELECT v FROM c WHERE k = 'a'::text AND k = 'a '::text
SELECT v FROM c WHERE k = 'a'::text AND k = 'a'::text
SELECT v FROM c WHERE k = 'a'::text AND k = 'a'
SELECT v FROM i WHERE k = 8 + 0 AND k = 9
SELECT v FROM i WHERE k = 1::smallint AND k = 1
-- A date key and a timestamp, which is not in a list or an array
SELECT v FROM dt WHERE k = timestamp '2024-01-01'
SELECT v FROM dt WHERE k = timestamp '2024-01-01 12:00'
SELECT v FROM dt WHERE k >= timestamp '2024-12-31 12:00'
SELECT v FROM dt WHERE k < timestamp '2025-01-01 00:00:01'
SELECT v FROM dt WHERE timestamp '2025-01-01' <= k
SELECT v FROM dt WHERE k BETWEEN timestamp '2024-02-01' AND date '2024-03-01'
SELECT v FROM dt WHERE k >= $1::timestamp | 2025-01-01 10:00
SELECT v FROM dt WHERE k >= timestamptz '2025-01-01 12:00+00'
SELECT v FROM dt WHERE k > now()
UPDATE dt SET v = 9 WHERE k = timestamp '2025-01-01' RETURNING v
DELETE FROM dt WHERE k >= timestamp '2024-06-01' AND k < timestamp '2024-07-01 01:00'
