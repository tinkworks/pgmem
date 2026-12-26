-- Statements of partition_locks_match_postgres_on_expressions_and_removed_joins
-- (partition_pruning_oracle.rs), on the EXPRESSIONS tables. ` | ` then the values bound to $1, $2, ...
SELECT * FROM rr WHERE k = 1.5
SELECT * FROM rr WHERE k = 0.1
SELECT * FROM rr WHERE k = '0.1'
SELECT * FROM rr WHERE k = 0.1::real
SELECT * FROM rr WHERE k = 1.5::float8
SELECT * FROM rr WHERE k = 1
SELECT * FROM rr WHERE k > 1
SELECT * FROM rr WHERE k IN (1.5, 0.1)
SELECT * FROM rr WHERE k = ANY ('{1.5}')
SELECT * FROM rr WHERE k = 1.5::numeric
SELECT * FROM f8 WHERE k = 0.1::real
SELECT * FROM xl JOIN s ON lower(xl.k) = s.k WHERE s.k = 'a'
SELECT * FROM xl JOIN s ON lower(xl.k) = s.k WHERE lower(xl.k) = 'a'
SELECT * FROM i JOIN xr ON xr.a + xr.b = i.k WHERE i.k = 1
SELECT * FROM i JOIN xr ON xr.a + xr.b = i.k WHERE xr.a + xr.b = 1
SELECT * FROM p JOIN xr ON xr.a + xr.b = p.k WHERE p.k = 1
SELECT * FROM p LEFT JOIN xr ON xr.a + xr.b = p.k WHERE p.k = 1
SELECT * FROM p FULL JOIN xr ON xr.a + xr.b = p.k WHERE coalesce(p.k, xr.a+xr.b) = 1
SELECT * FROM p JOIN xr ON xr.a + xr.b = p.k JOIN i ON i.k = xr.a + xr.b WHERE p.k = 1
SELECT * FROM p JOIN i ON i.k = p.k + 1 WHERE p.k + 1 = 1
SELECT * FROM p JOIN i ON i.k = p.k + p.v WHERE p.k + p.v = 1
SELECT * FROM i JOIN p ON i.k = abs(p.v) JOIN u ON u.k = abs(p.v) WHERE u.k = 1
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k
SELECT p.v, u.v FROM p LEFT JOIN u ON u.k = p.k
SELECT p.* FROM p LEFT JOIN u USING (k)
SELECT k FROM p LEFT JOIN u USING (k)
SELECT p.v FROM p LEFT JOIN i ON i.k = p.k
SELECT DISTINCT p.v FROM p LEFT JOIN i ON i.k = p.k
SELECT p.v FROM p LEFT JOIN w ON w.k = p.k AND w.z = 1
SELECT p.v FROM p LEFT JOIN w ON w.k = p.k
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k WHERE u.v IS NULL
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k AND u.v > 1
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k AND p.v > 1
SELECT count(*) FROM p LEFT JOIN u ON u.k = p.k
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k ORDER BY u.v
SELECT p.v FROM u RIGHT JOIN p ON u.k = p.k
SELECT i.v FROM i LEFT JOIN u ON u.k = i.k WHERE i.k = 1
SELECT p.v FROM p LEFT JOIN (u JOIN w ON w.k = u.k AND w.z = 1) ON u.k = p.k
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k LEFT JOIN w ON w.k = u.k AND w.z = 2
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k LEFT JOIN i ON i.k = u.k
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k FOR SHARE OF p
SELECT p.v FROM p LEFT JOIN u ON u.k = 1
SELECT a.v FROM u a JOIN u b ON a.k = b.k
SELECT a.v FROM u a JOIN u b ON a.k = b.k WHERE a.k = 1
UPDATE p SET v = 1 FROM i LEFT JOIN u ON u.k = i.k WHERE i.k = p.k
UPDATE p SET v = x.v FROM (SELECT i.k, i.v FROM i LEFT JOIN u ON u.k = i.k) x WHERE x.k = p.k
UPDATE i SET v = p.v FROM pv p WHERE p.k = i.k
DELETE FROM i USING (SELECT p.k FROM p LEFT JOIN u ON u.k = p.k) x WHERE x.k = i.k
DELETE FROM i WHERE k IN (SELECT p.k FROM p LEFT JOIN u ON u.k = p.k)
UPDATE i SET v = 1 WHERE EXISTS (SELECT 1 FROM p LEFT JOIN u ON u.k = p.k WHERE p.k = i.k)
INSERT INTO p SELECT p.k, p.v FROM p LEFT JOIN u ON u.k = p.k
MERGE INTO i USING (SELECT p.k FROM p LEFT JOIN u ON u.k = p.k) x ON x.k = i.k WHEN MATCHED THEN DELETE
SELECT * FROM pv
WITH c AS (SELECT p.v FROM p LEFT JOIN u ON u.k = p.k) SELECT * FROM c
SELECT p.k FROM p LEFT JOIN u ON u.k = p.k UNION SELECT 1
SELECT pt.k FROM pt LEFT JOIN uc ON uc.k = pt.k
SELECT pt.k FROM pt LEFT JOIN ut ON ut.k = pt.k
SELECT pt.c FROM pt LEFT JOIN ut ON ut.k = pt.c
SELECT pt.n FROM pt LEFT JOIN u ON u.k = pt.n
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k + 1
SELECT p.v FROM p LEFT JOIN u ON u.k IN (3)
SELECT p.v FROM p LEFT JOIN u ON u.k = 1.5
SELECT p.v FROM p LEFT JOIN u ON u.k IN (3, 4)
SELECT p.v FROM p LEFT JOIN u ON u.k IS NOT DISTINCT FROM p.k
SELECT p.v FROM p LEFT JOIN u ON true
SELECT p.v FROM p LEFT JOIN u ON u.k = u.v
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k OR u.k = 1
SELECT p.v FROM p FULL JOIN u ON u.k = p.k
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k WHERE p.k IN (SELECT k FROM i WHERE i.k = u.k)
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k JOIN i ON i.k = p.k
SELECT u FROM p LEFT JOIN u ON u.k = p.k
SELECT count(u.*) FROM p LEFT JOIN u ON u.k = p.k
SELECT p.v FROM p LEFT JOIN (u LEFT JOIN w ON w.k = u.k AND w.z = 1) ON u.k = p.k
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k LEFT JOIN w ON w.k = p.k AND w.z = u.v
SELECT p.v FROM p LEFT JOIN w ON w.k = p.k AND w.z = p.v
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k LEFT JOIN i ON i.k = p.k AND u.v = 1
SELECT p.v FROM p LEFT JOIN u a ON a.k = p.k LEFT JOIN u b ON b.k = p.v
SELECT p.k FROM p LEFT JOIN u ON u.k = p.k GROUP BY p.k HAVING max(u.v) > 1
SELECT p.k, sum(p.v) OVER (PARTITION BY u.v) FROM p LEFT JOIN u ON u.k = p.k
SELECT p.k, sum(p.v) OVER w FROM p LEFT JOIN u ON u.k = p.k WINDOW w AS (ORDER BY u.v)
SELECT 1 FROM p LEFT JOIN u ON u.k = p.k WHERE false
SELECT p.v FROM p NATURAL LEFT JOIN u
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k WHERE u.k = p.k
SELECT DISTINCT ON (u.v) p.v FROM p LEFT JOIN u ON u.k = p.k
SELECT p.v FROM p LEFT JOIN ONLY u ON u.k = p.k
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k LEFT JOIN w ON w.z = 1 AND w.k = coalesce(u.k, 1)
SELECT 1 FROM (i t0 FULL JOIN p t2 ON t0.k = t2.v) LEFT JOIN ir t3 ON t3.k = t0.k AND t3.v = 0 WHERE coalesce(t0.k, t2.v) = 3 AND t3.v IS NULL
SELECT 1 FROM (p LEFT JOIN i t0 ON t0.k = p.k AND t0.k = 1) LEFT JOIN ir t3 ON t3.k = t0.k WHERE t3.v IS NULL
SELECT 1 FROM (p LEFT JOIN xr t0 ON t0.a + t0.b = p.k AND t0.a + t0.b = 1) LEFT JOIN ir t3 ON t3.k = t0.a + t0.b WHERE t3.v IS NULL
SELECT t0.v FROM ir t0 WHERE t0.k = 1 AND t0.k = 2
SELECT t0.v FROM ir t0, i WHERE t0.k = 1 AND t0.k = 2
SELECT t0.v FROM xl t0 LEFT JOIN u t1 ON t1.k = 2 WHERE lower(t0.k) = 'a' AND lower(t0.k) = 'A'
SELECT t0.v FROM ir t0 LEFT JOIN u t1 ON t1.k = 2 WHERE t0.k = 1 AND t0.k = 2
SELECT t0.v FROM ir t0 LEFT JOIN u t1 ON t1.k = 2 WHERE t0.k = 1 AND t0.v = 5
SELECT * FROM vt WHERE upper(k::text) = 'A'
SELECT * FROM vt WHERE upper(k::text) = 'A' AND v = 1
SELECT * FROM vt, p WHERE upper(vt.k::text) = 'A'
SELECT t3.v FROM w LEFT JOIN xl t3 ON t3.v = 1 WHERE lower(t3.k) = 'b'
SELECT t3.v FROM w, xl t3 WHERE lower(t3.k) = 'a'
SELECT i.v FROM i LEFT JOIN u ON u.k = i.k WHERE i.v > NULL
SELECT i.v FROM i LEFT JOIN u ON u.k = i.k WHERE NULL
SELECT i.v FROM i LEFT JOIN p ON p.k = i.k WHERE i.v > NULL
SELECT i.v FROM i LEFT JOIN u ON u.k = i.k AND false
SELECT i.v FROM i LEFT JOIN u ON u.k = i.k WHERE i.k = 1 AND i.k = 1
SELECT * FROM rr WHERE k = -1.5
SELECT * FROM rr WHERE k = $1 | 0.1
SELECT * FROM rr WHERE k = $1::float8 | 0.1
SELECT * FROM rr WHERE k = ANY ($1) | {0.1,7}
SELECT * FROM rr WHERE k = ANY (ARRAY[0.1, 1.5])
SELECT * FROM rr WHERE k = ANY (ARRAY['0.1', 1.5])
SELECT * FROM rr WHERE k = ANY (ARRAY[0.1::real])
SELECT * FROM rr WHERE k = ANY ('{0.1}'::float8[])
SELECT * FROM rr WHERE k IN (0.1)
SELECT * FROM rr WHERE k IN ('0.1')
SELECT * FROM rr WHERE k IN (0.1, 1.5::float8)
SELECT * FROM rr WHERE k IN (0.1, 7)
SELECT * FROM rr WHERE k NOT IN (0.1, 1.5)
SELECT * FROM rr WHERE k <> 0.1
SELECT * FROM rr WHERE k <> 0.1::real
SELECT * FROM rr WHERE k IS NULL
SELECT * FROM rr WHERE k = 0.05::real * 2
SELECT * FROM rr WHERE k BETWEEN 0.1 AND 1
SELECT * FROM rs WHERE k < 0.1
SELECT * FROM rs WHERE k < 0.1::real
SELECT * FROM rs WHERE k <= 0.1
SELECT * FROM rs WHERE k >= 1.5
SELECT * FROM rs WHERE k = 'NaN'
SELECT * FROM rs WHERE k > 1e300
UPDATE rr SET v = 5 WHERE k = 0.1::real RETURNING v
DELETE FROM rr WHERE k = 0.1 RETURNING v
SELECT * FROM rr JOIN rs ON rr.k = rs.k WHERE rr.k = 1.5
SELECT * FROM p JOIN xr ON p.k = xr.a + xr.b WHERE p.k = 1
SELECT * FROM p FULL JOIN xr ON p.k = xr.a + xr.b WHERE coalesce(p.k, xr.a + xr.b) = 1
SELECT * FROM xc JOIN i ON i.k = coalesce(xc.a, 1) WHERE i.k = 1
SELECT * FROM xc LEFT JOIN i ON i.k = coalesce(xc.a, 1) WHERE coalesce(xc.a, 1) = 1
SELECT * FROM vt JOIN s ON upper(vt.k) = s.k WHERE s.k = 'A'
SELECT * FROM vt JOIN s ON upper(vt.k::text) = s.k WHERE s.k = 'A'
SELECT * FROM xl JOIN vt ON lower(xl.k) = lower(vt.k) WHERE lower(vt.k) = 'a'
SELECT * FROM xl JOIN s ON lower(xl.k) = s.k COLLATE "C" WHERE s.k = 'a'
SELECT * FROM xl JOIN pt ON lower(xl.k) = pt.c WHERE pt.c = 'a'
SELECT * FROM p JOIN i ON i.k = p.k + 1 AND p.k + 1 = 1
SELECT * FROM p JOIN i ON i.k = p.v + 1 WHERE 1 + p.v = 1
SELECT * FROM b JOIN i ON b.k = i.k::bigint WHERE i.k::bigint = 1
SELECT * FROM p JOIN i ON i.k = p.k + floor(random())::int WHERE p.k + floor(random())::int = 1
SELECT * FROM p, i, xr WHERE i.k = p.k * 2 AND xr.a + xr.b = i.k AND p.k * 2 = 2
UPDATE i SET v = xr.v FROM xr WHERE xr.a + xr.b = i.k AND i.k = 1
DELETE FROM i USING xl WHERE i.v = xl.v AND lower(xl.k) = 'a'
SELECT xl.v FROM p LEFT JOIN xl ON xl.v = p.v WHERE lower(xl.k) = 'b'
SELECT xl.v FROM p LEFT JOIN xl ON xl.v = p.v WHERE coalesce(xl.k, 'b') = 'b'
SELECT 1 FROM (xr LEFT JOIN xl ON xr.a = xl.v FULL JOIN u ON xr.a + xr.b = u.v) LEFT JOIN xc ON coalesce(xc.a, 1) = xr.a + xr.b WHERE coalesce(xr.a + xr.b, u.v) = 3
SELECT 1 FROM s LEFT JOIN u ON u.k = s.v AND u.v = 1 LEFT JOIN xr ON xr.a + xr.b = u.k AND s.v = xr.a WHERE s.v = 3
SELECT p.v FROM p LEFT JOIN u ON u.k = $1 | 1
SELECT p.v FROM p LEFT JOIN u ON u.k = abs(-2)
SELECT p.v FROM p LEFT JOIN u ON p.k = u.k AND u.k IS NOT NULL
SELECT p.k FROM p LEFT JOIN xl ON lower(xl.k) = 'a'
SELECT p.v FROM p LEFT JOIN h1u ON h1u.k = p.k
SELECT p.v FROM p LEFT JOIN px ON px.k = p.k
SELECT p.v FROM p LEFT JOIN kv ON lower(kv.k) = 'a'
SELECT string_agg(p.v::text, ',' ORDER BY u.v) FROM p LEFT JOIN u ON u.k = p.k
SELECT percentile_disc(0.5) WITHIN GROUP (ORDER BY u.v) FROM p LEFT JOIN u ON u.k = p.k
SELECT count(*) FILTER (WHERE u.v = 1) FROM p LEFT JOIN u ON u.k = p.k
SELECT u.ctid IS NULL FROM p LEFT JOIN u ON u.k = p.k
SELECT (u).v FROM p LEFT JOIN u ON u.k = p.k
SELECT x.v FROM (p LEFT JOIN u USING (k)) AS x (k, a, v)
SELECT v FROM (p LEFT JOIN u USING (k)) AS x (k, a, v)
SELECT p.v AS v FROM p LEFT JOIN u ON u.k = p.k ORDER BY 1
SELECT * FROM p LEFT JOIN u ON u.k = p.k
SELECT u.* FROM p LEFT JOIN u ON u.k = p.k
SELECT u.k FROM p LEFT JOIN u USING (k)
SELECT i.v FROM i LEFT JOIN u ON u.k = i.k WHERE i.k = 1 AND i.k = 2
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k FOR UPDATE OF p
SELECT p.v FROM p WHERE p.k IN (SELECT i.k FROM i LEFT JOIN u ON u.k = i.k) FOR SHARE
