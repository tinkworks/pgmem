-- Statements that call user functions, and outer joins the planner removes: of subqueries and views, and
-- in queries with subqueries, LATERAL items and joins that rename their columns.
SELECT * FROM i WHERE k = vone()
SELECT * FROM i WHERE k = sone()
SELECT * FROM i WHERE k = vpl()
SELECT * FROM i WHERE k = spl()
SELECT * FROM i WHERE k = twice(1) - 1
SELECT * FROM i WHERE k = ret_std(0)
SELECT * FROM i WHERE atom(k) = 1
SELECT * FROM i WHERE k = atom(1)
SELECT * FROM i WHERE k = strictf(NULL)
SELECT * FROM i WHERE k = strictf(1)
SELECT * FROM i WHERE k = stricts(1)
SELECT * FROM i WHERE k = cfg()
SELECT * FROM i WHERE k = sd()
SELECT * FROM i WHERE k = boom(1)
SELECT * FROM i WHERE false AND k = boom(0)
SELECT * FROM i WHERE k = safe(0)
SELECT * FROM i WHERE k = nested(1)
SELECT * FROM i WHERE k = loopy(1)
SELECT * FROM i WHERE k IN (loopy(1), one())
SELECT * FROM i WHERE k = ov(1)
SELECT * FROM i WHERE k = ov('x'::text)
SELECT * FROM i WHERE k = ANY (arr())
SELECT * FROM i WHERE k = loopy(1) + 0
SELECT * FROM i WHERE k = 1 AND recf()
SELECT * FROM i WHERE k = 1 OR recf()
SELECT * FROM i WHERE recf()
SELECT * FROM i WHERE isone(k) OR k = 1
SELECT * FROM i WHERE NOT isone(k)
SELECT * FROM i WHERE isone(k) AND v = 1
UPDATE i SET v = 5 WHERE isone(k)
UPDATE i SET v = 5 WHERE k = plone(0)
DELETE FROM i WHERE k = loopy(2)
SELECT * FROM ak WHERE app.key(k) = 1
SELECT * FROM ak WHERE app.key(k) IN (0, 1)
SELECT * FROM ak WHERE app.key(k) = app.key(3)
SELECT * FROM ak WHERE app.key(k) IS NULL
SELECT * FROM ak WHERE app.key(k) = 1 AND k > 3
SELECT * FROM ak WHERE k = 1
UPDATE ak SET v = 9 WHERE app.key(k) = 0
DELETE FROM ak WHERE app.key(k) = 1
SELECT * FROM vc WHERE tolow(k) = 'a'
SELECT * FROM vc WHERE lower(k) = 'a'
SELECT * FROM vc WHERE norm(k) = 'a'
SELECT * FROM n WHERE norm(k) = lower('A')
SELECT * FROM n WHERE lower(k) IN ('a', 'c')
SELECT * FROM n WHERE pnorm(k) = 'a'
SELECT * FROM d WHERE k = dt()
SELECT * FROM d WHERE k < dt()
SELECT * FROM d WHERE k BETWEEN dt() - 1 AND dt() + 1
SELECT * FROM mix WHERE a = 0 AND app.key(b) = 1
SELECT * FROM mix WHERE a = 1 AND app.key(b) = 1
SELECT * FROM ho WHERE twice(k) = 2
SELECT * FROM ho WHERE k + k = 2
SELECT * FROM ho WHERE twice(k) = 6
SELECT * FROM p JOIN i ON i.k = plone(p.k) WHERE plone(p.k) = 1
SELECT * FROM p JOIN ak ON p.k = app.key(ak.k) WHERE p.k = 1
SELECT * FROM p LEFT JOIN i ON i.k = p.k WHERE stricts(i.k) = 1
SELECT * FROM p LEFT JOIN i ON i.k = p.k WHERE strictf(i.k) = 1
SELECT * FROM p LEFT JOIN i ON i.k = p.k WHERE plone(i.k) = 2
SELECT * FROM p LEFT JOIN i ON i.k = p.k AND isone(p.k)
SELECT * FROM p LEFT JOIN i ON i.k = p.k AND isone(i.k)
SELECT * FROM p JOIN i ON isone(i.k)
SELECT p.v FROM p LEFT JOIN u ON u.k = one()
SELECT p.v FROM p LEFT JOIN u ON u.k = plone(1)
SELECT p.v FROM p LEFT JOIN u ON u.k = plone(p.k)
SELECT p.v FROM p LEFT JOIN u ON plone(u.k) = p.k
SELECT * FROM i WHERE k = one()
SELECT * FROM i WHERE k = plone(0)
SELECT * FROM i WHERE isone(k)
SELECT * FROM n WHERE norm(k) = 'a'
SELECT * FROM n WHERE lower(k) = 'a'
SELECT * FROM m WHERE pnorm(k) = 'a'
SELECT * FROM m WHERE pnorm(k) = pnorm('A')
SELECT p.v, (SELECT max(i.v) FROM i WHERE i.k = p.k) FROM p LEFT JOIN u ON u.k = p.k
SELECT p.v, (SELECT max(i.v) FROM i WHERE i.k = u.v) FROM p LEFT JOIN u ON u.k = p.k
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k WHERE p.k IN (SELECT k FROM p p2)
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k WHERE EXISTS (SELECT 1 FROM p p2 WHERE p2.k = p.k)
SELECT p.v, x.k FROM p LEFT JOIN u ON u.k = p.k, LATERAL (SELECT p.k) x
SELECT p.v, x.k FROM p LEFT JOIN u ON u.k = p.k, LATERAL (SELECT u.v AS k) x
SELECT p.v, x FROM p LEFT JOIN u ON u.k = p.k, generate_series(1, p.v) x
SELECT j.b FROM (p LEFT JOIN u ON u.k = p.k) AS j (a, b, c, d)
SELECT j.d FROM (p LEFT JOIN u ON u.k = p.k) AS j (a, b, c, d)
SELECT p.v FROM p LEFT JOIN (SELECT k, v FROM u) s ON s.k = p.k
SELECT p.v FROM p LEFT JOIN (SELECT k, v FROM u WHERE v = 1) s ON s.k = p.k
SELECT p.v FROM p LEFT JOIN (SELECT k, count(*) FROM i GROUP BY k) s ON s.k = p.k
SELECT p.v FROM p LEFT JOIN (SELECT DISTINCT k FROM i) s ON s.k = p.k
SELECT p.v FROM p LEFT JOIN (SELECT DISTINCT k, v FROM i) s ON s.k = p.k
SELECT p.v FROM p LEFT JOIN (SELECT k FROM i UNION SELECT k FROM u) s ON s.k = p.k
SELECT p.v FROM p LEFT JOIN (SELECT k FROM i UNION ALL SELECT k FROM u) s ON s.k = p.k
SELECT p.v FROM p LEFT JOIN (SELECT count(*) c FROM i) s ON true
SELECT p.v FROM p LEFT JOIN (SELECT k, 1 AS one FROM u) s ON s.k = p.k AND s.one = 1
SELECT p.v FROM p LEFT JOIN (SELECT k FROM u LIMIT 1) s ON s.k = p.k
SELECT p.v FROM p LEFT JOIN uv ON uv.k = p.k
SELECT p.v FROM p LEFT JOIN (SELECT k + 0 AS k FROM u) s ON s.k = p.k
SELECT p.v FROM p LEFT JOIN (SELECT k, v FROM u WHERE v > 0 ORDER BY v) s ON s.k = p.k
SELECT p.v FROM p LEFT JOIN (SELECT u.k, i.v FROM u LEFT JOIN i ON i.k = u.k) s ON s.k = p.k
UPDATE p SET v = (SELECT i.v FROM i LEFT JOIN u ON u.k = i.k LIMIT 1)
SELECT p.v FROM p WHERE p.k = (SELECT min(i.k) FROM i LEFT JOIN u ON u.k = i.k) FOR UPDATE
SELECT j.a FROM (p LEFT JOIN u USING (k)) AS j (a, b, c)
SELECT j.c FROM (p LEFT JOIN u USING (k)) AS j (a, b, c)
SELECT c FROM (p LEFT JOIN u USING (k)) AS j (a, b, c)
SELECT b FROM (p LEFT JOIN u USING (k)) AS j (a, b, c)
SELECT b FROM (u RIGHT JOIN p USING (k)) AS j (a, b, c)
SELECT c FROM (u RIGHT JOIN p USING (k)) AS j (a, b, c)
SELECT c FROM (u RIGHT JOIN p ON p.k = u.k) AS j (a, b, c, d)
SELECT a FROM (u RIGHT JOIN p ON p.k = u.k) AS j (a, b, c, d)
SELECT a FROM (i JOIN p ON p.k = i.k) AS j (a, b, c, d) WHERE a = 1
SELECT a FROM (i JOIN p ON p.k = i.k) AS j (a, b, c, d) WHERE j.c = 1
SELECT p.v FROM p LEFT JOIN (SELECT k AS z, v FROM u) s ON s.z = p.k
SELECT s.v FROM p LEFT JOIN (SELECT k AS z, v FROM u) s ON s.z = p.k
SELECT p.v FROM p LEFT JOIN (SELECT * FROM u) s ON s.k = p.k
SELECT p.v FROM p LEFT JOIN (SELECT * FROM u) s USING (k)
SELECT p.v FROM p LEFT JOIN (SELECT * FROM (SELECT * FROM u) t WHERE v > 1) s ON s.k = p.k
SELECT p.v FROM p LEFT JOIN (SELECT k, random() m FROM u) s ON s.k = p.k
SELECT p.v FROM p LEFT JOIN (SELECT k, generate_series(1,2) m FROM u) s ON s.k = p.k
SELECT p.v FROM p LEFT JOIN (SELECT k FROM u WHERE EXISTS (SELECT 1 FROM i WHERE i.k = u.k)) s ON s.k = p.k
SELECT p.v FROM p LEFT JOIN (SELECT k, max(v) m FROM i GROUP BY 1) s ON s.k = p.k
SELECT p.v FROM p LEFT JOIN (SELECT k, v, count(*) FROM i GROUP BY k, v) s ON s.k = p.k
SELECT p.v FROM p LEFT JOIN (SELECT k, v, count(*) FROM i GROUP BY k, v) s ON s.k = p.k AND s.v = p.v
SELECT p.v FROM p LEFT JOIN (SELECT k, v, count(*) FROM i GROUP BY k, v) s ON s.k = p.k AND s.v = 3
SELECT p.v FROM p LEFT JOIN (SELECT count(*) FROM i GROUP BY k) s ON s.count = p.k
SELECT p.v FROM p LEFT JOIN (SELECT DISTINCT ON (k) k, v FROM i) s ON s.k = p.k
SELECT p.v FROM p LEFT JOIN (SELECT DISTINCT ON (k) v FROM i) s ON s.v = p.k
SELECT p.v FROM p LEFT JOIN (SELECT k FROM i GROUP BY k HAVING count(*) > 1) s ON s.k = p.k
SELECT p.v FROM p LEFT JOIN (SELECT k FROM i GROUP BY k ORDER BY k LIMIT 3) s ON s.k = p.k
SELECT p.v FROM p LEFT JOIN (SELECT k FROM i INTERSECT SELECT k FROM u) s ON s.k = p.k
SELECT p.v FROM p LEFT JOIN (SELECT k FROM i EXCEPT ALL SELECT k FROM u) s ON s.k = p.k
SELECT p.v FROM p LEFT JOIN (SELECT k, row_number() OVER (ORDER BY v) FROM u) s ON s.k = p.k
SELECT p.v FROM p LEFT JOIN (SELECT k FROM i GROUP BY k) s ON s.k < p.k
SELECT p.v FROM p LEFT JOIN (SELECT k::bigint AS k FROM i GROUP BY 1) s ON s.k = p.k
SELECT p.v FROM p LEFT JOIN (SELECT k FROM i GROUP BY k) s ON s.k = p.k ORDER BY s.k
SELECT p.v FROM p LEFT JOIN uv ON uv.k = p.k AND uv.v = 3
SELECT p.v FROM p LEFT JOIN gv ON gv.g = p.k
SELECT p.v FROM p LEFT JOIN gv ON gv.g = p.k WHERE gv.n > 1
SELECT p.v FROM p LEFT JOIN bv ON bv.k = p.k
SELECT p.v FROM p LEFT JOIN jv ON jv.k = p.k
SELECT p.v FROM p LEFT JOIN rv r ON r.kk = p.k
SELECT p.v FROM p LEFT JOIN rv r ON r.vv = p.k
SELECT p.v FROM p LEFT JOIN rv r (a, b) ON r.a = p.k
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k AND EXISTS (SELECT 1 FROM i WHERE i.k = p.k)
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k AND EXISTS (SELECT 1 FROM i WHERE i.k = u.v)
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k WHERE EXISTS (SELECT 1 FROM i WHERE i.k = u.v)
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k WHERE p.v = ANY (SELECT i.v FROM i WHERE i.k = p.k)
SELECT p.v, ARRAY(SELECT v FROM i ORDER BY v) FROM p LEFT JOIN u ON u.k = p.k
SELECT p.v, (SELECT max(v) FROM i) FROM p LEFT JOIN u ON u.k = p.k
SELECT p.v, (SELECT max(u.v) FROM i) FROM p LEFT JOIN u ON u.k = p.k
SELECT p.v, (SELECT u.v FROM u WHERE u.k = p.k) FROM p LEFT JOIN u ON u.k = p.k
WITH u AS (SELECT 1 AS k, 2 AS v) SELECT p.v FROM p LEFT JOIN u ON u.k = p.k
WITH i AS (SELECT 1 AS a) SELECT p.v, (SELECT max(a) FROM i) FROM p LEFT JOIN u ON u.k = p.k
SELECT p.v FROM p LEFT JOIN (SELECT k FROM i GROUP BY k) s ON s.k = p.k FOR UPDATE OF p
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k LEFT JOIN (SELECT k FROM i GROUP BY k) s ON s.k = u.v
SELECT u.v FROM p LEFT JOIN u ON u.k = p.k LEFT JOIN (SELECT k FROM i GROUP BY k) s ON s.k = u.v
SELECT p.v FROM p LEFT JOIN (u LEFT JOIN (SELECT k FROM i GROUP BY k) s ON s.k = u.v) ON u.k = p.k
SELECT p.v FROM p LEFT JOIN (SELECT v FROM u) s ON s.v = p.k
SELECT p.v FROM p LEFT JOIN (SELECT k, count(*) c FROM (SELECT * FROM i UNION ALL SELECT * FROM u) q GROUP BY k) s ON s.k = p.k
SELECT p.v, x.m FROM p LEFT JOIN u ON u.k = p.k LEFT JOIN LATERAL (SELECT max(v) m FROM i WHERE i.k = p.k) x ON true
SELECT x.m FROM p LEFT JOIN u ON u.k = p.k LEFT JOIN LATERAL (SELECT max(v) m FROM i WHERE i.k = u.v) x ON true
SELECT * FROM i WHERE k = boom(0)
SELECT * FROM i WHERE k = plone($1) | 0
SELECT * FROM i WHERE k = plone($1) | \N
SELECT * FROM i WHERE k = stricts($1) | \N
SELECT * FROM i WHERE k = strictf($1) | \N
SELECT * FROM i WHERE k = stricts($1) AND isone(k) | 2
DELETE FROM i WHERE k = twice($1) RETURNING v | 1
UPDATE ak SET v = 9 WHERE app.key(k) = $1 RETURNING k | 1
UPDATE i SET v = 5 WHERE isone(k) RETURNING v
DELETE FROM vc WHERE lower(k) = 'a' RETURNING v
DELETE FROM ho WHERE k + k = 2 RETURNING v
DELETE FROM i WHERE k = safe(0) RETURNING v
SELECT (SELECT count(*) FROM p WHERE k = 1) FROM (SELECT * FROM i WHERE v = 1) t0 LEFT JOIN (SELECT max(k) AS k, min(v) AS v FROM u) t1 ON t1.k = t0.k FULL JOIN gv2 t2 ON t2.k = t0.k
SELECT (SELECT count(*) FROM p WHERE k = 1) FROM i t0 INNER JOIN (SELECT q.v, q.k FROM (SELECT k, count(*)::int AS v FROM p GROUP BY k) q WHERE q.v > 0) t1 ON t1.k = t0.v WHERE t0.k > t0.k
SELECT (SELECT count(*) FROM p WHERE k = 1) FROM i t0 LEFT JOIN u t1 ON t1.k = t0.v LEFT JOIN i t2 ON t2.k = t0.k AND (t0.k = t2.k OR t2.v = plone(0))
SELECT (SELECT count(*) FROM p WHERE k = 1) FROM p t0 LEFT JOIN p t1 ON t1.v = 3 AND t0.k = t0.k LEFT JOIN (SELECT DISTINCT k, v FROM u) t2 ON t2.k = t1.k
SELECT (SELECT count(*) FROM p WHERE k = 1), (SELECT count(*) FROM p WHERE k = 2) FROM (SELECT DISTINCT ON (k) k, v FROM u ORDER BY k, v) t0 LEFT JOIN i t1 ON t1.v = t0.v RIGHT JOIN rv2 t2 ON t2.v = t1.v AND t1.k = t0.k WHERE t0.v = 1
SELECT (SELECT count(*) FROM p WHERE k = 1), (SELECT max(x.v) FROM p x WHERE x.k = t0.k) FROM i t0 LEFT JOIN LATERAL (SELECT max(x.v) AS k, 1 AS v FROM i x WHERE x.k = t0.v) t1 ON t1.v = t0.k
SELECT (SELECT count(*) FROM p WHERE k = 1), 1 FROM u t0 LEFT JOIN gv2 t1 ON t1.k = t0.k AND 1 > plone(0) LEFT JOIN (SELECT k, v FROM i UNION SELECT k, v FROM p) t2 ON t2.k = t1.k
SELECT (SELECT count(*) FROM p WHERE k = 1), t0.k FROM p t0 RIGHT JOIN uv t1 ON t1.k = t0.k AND t0.k IN (2, 1) INNER JOIN (SELECT q.v, q.k FROM (SELECT k, count(*)::int AS v FROM p GROUP BY k) q WHERE q.v > 0) t2 ON t2.k = t0.v
SELECT (SELECT count(*) FROM p WHERE k = 1), t1.v FROM i t0 LEFT JOIN (SELECT k + 0 AS k, v FROM p) t1 ON t1.k = ret_std(t0.k) LEFT JOIN i t2 ON t2.k = t1.k AND loopy(1) > one() WHERE t1.v = twice(t0.k)
SELECT (SELECT count(*) FROM p WHERE k = 2) FROM i t0 FULL JOIN i t1 ON t1.k = t0.v WHERE t0.v = plone(t1.k)
SELECT (SELECT count(*) FROM p WHERE k = 2) FROM i t0 LEFT JOIN rv2 t1 ON t1.k = t0.k FULL JOIN p t2 ON t2.k = t0.k
SELECT (SELECT count(*) FROM p WHERE k = 2) FROM p t0 LEFT JOIN (SELECT k, 1 AS v FROM u) t1 ON t1.v = t0.k WHERE t0.k = plone(0)
SELECT (SELECT count(*) FROM p WHERE k = 2) FROM u t0 INNER JOIN (SELECT k, v FROM u GROUP BY k, v) t1 ON t1.k = t0.k WHERE t1.v IN (2, 3)
SELECT (SELECT count(*) FROM p WHERE k = 2), (SELECT max(x.v) FROM i x WHERE x.k = t2.k) FROM i t0 FULL JOIN (SELECT v AS k, k AS v FROM p) t1 ON t1.k = t0.v LEFT JOIN uv t2 ON t2.v = t0.k
SELECT (SELECT count(*) FROM p WHERE k = 2), 1 FROM i t0 RIGHT JOIN u t1 ON t1.k = t0.k AND t1.k IN (2, 1) LEFT JOIN u t2 ON t2.v = t0.v
SELECT (SELECT count(*) FROM p WHERE k = 2), t0.k FROM i t0 RIGHT JOIN (SELECT DISTINCT k, v FROM u) t1 ON t1.k = stricts(t0.v)
SELECT (SELECT count(*) FROM p WHERE k = 2), t0.v FROM p t0 LEFT JOIN u t1 ON t1.k = twice(t0.v)
SELECT (SELECT max(x.v) FROM i x WHERE x.k = t0.k) FROM i t0 LEFT JOIN (SELECT max(k) AS k, min(v) AS v FROM p) t1 ON t1.k = t0.v
SELECT (SELECT max(x.v) FROM i x WHERE x.k = t0.k) FROM u t0 LEFT JOIN (SELECT k + 0 AS k, v FROM u) t1 ON t1.k = t0.k LEFT JOIN (SELECT k, max(v) AS v FROM p GROUP BY k) t2 ON t2.v = t1.k AND t1.k IN (2, 1)
SELECT (SELECT max(x.v) FROM i x WHERE x.k = t0.k), (SELECT max(x.v) FROM p x WHERE x.k = t0.v) FROM i t0 LEFT JOIN p t1 ON t1.v = t0.k AND t0.v = stricts(2)
SELECT (SELECT max(x.v) FROM i x WHERE x.k = t0.k), t0.k FROM p t0 FULL JOIN (SELECT k, v FROM p) t1 ON t1.k = t0.k WHERE t0.k = t0.k
SELECT (SELECT max(x.v) FROM i x WHERE x.k = t0.v) FROM i t0 LEFT JOIN u t1 ON t1.k = 2 AND t0.k IS NOT NULL INNER JOIN uv t2 ON t2.k = t1.v
SELECT (SELECT max(x.v) FROM i x WHERE x.k = t0.v), t0.v FROM i t0 LEFT JOIN (SELECT k, 1 AS v FROM p) t1 ON t1.v = t0.k INNER JOIN (SELECT DISTINCT k, v FROM p) t2 ON t2.k = t1.k
SELECT (SELECT max(x.v) FROM i x WHERE x.k = t1.k), t1.v FROM i t0 FULL JOIN (SELECT k, v FROM i GROUP BY k, v) t1 ON t1.k = t0.v
SELECT (SELECT max(x.v) FROM p x WHERE x.k = t0.k) FROM i t0 FULL JOIN i t1 ON t1.k = t0.k WHERE isone(t0.k)
SELECT (SELECT max(x.v) FROM p x WHERE x.k = t0.k) FROM p t0 FULL JOIN (SELECT v AS k, k AS v FROM i) t1 ON t1.k = t0.k FULL JOIN i t2 ON t2.k = t1.k WHERE t0.k = stricts(2)
SELECT (SELECT max(x.v) FROM p x WHERE x.k = t0.k), (SELECT count(*) FROM p WHERE k = 1) FROM i t0 RIGHT JOIN i t1 ON t1.k = t0.k
SELECT (SELECT max(x.v) FROM p x WHERE x.k = t0.k), (SELECT max(x.v) FROM p x WHERE x.k = t0.k) FROM i t0 LEFT JOIN (SELECT k, v FROM p) t1 ON t1.k = t0.k
SELECT (SELECT max(x.v) FROM p x WHERE x.k = t0.k), t0.k FROM i t0 FULL JOIN (SELECT q.k, q.v FROM (SELECT * FROM i) q) t1 ON t1.k = t0.k FULL JOIN (SELECT q.v, q.k FROM (SELECT k, count(*)::int AS v FROM i GROUP BY k) q WHERE q.v > 0) t2 ON t2.k = t1.k
SELECT (SELECT max(x.v) FROM p x WHERE x.k = t0.k), t1.k FROM p t0 LEFT JOIN i t1 ON t1.v = t0.k
SELECT (SELECT max(x.v) FROM p x WHERE x.k = t0.v) FROM rv2 t0 FULL JOIN gv2 t1 ON t1.k = t0.v
SELECT (SELECT max(x.v) FROM p x WHERE x.k = t0.v), 1 FROM p t0 LEFT JOIN uv t1 ON t1.k = one() LEFT JOIN p t2 ON t2.k = t0.k
SELECT (SELECT max(x.v) FROM p x WHERE x.k = t1.k), t0.k FROM i t0 LEFT JOIN (SELECT v AS k, k AS v FROM u) t1 ON t1.k = t0.k FULL JOIN i t2 ON t2.k = t0.v
SELECT 1 FROM (SELECT k, v FROM u) t0 LEFT JOIN (SELECT DISTINCT ON (k) k, v FROM i ORDER BY k, v) t1 ON t1.k = 1 RIGHT JOIN (SELECT k, v FROM i UNION SELECT k, v FROM p) t2 ON t2.k = t0.k AND t2.k = t1.v
SELECT 1 FROM i t0 INNER JOIN p t1 ON t1.k = t0.v LEFT JOIN LATERAL (SELECT max(x.v) AS k, 1 AS v FROM i x WHERE x.k = t1.k) t2 ON t2.k = t0.k WHERE t0.k = t2.k
SELECT 1 FROM i t0 LEFT JOIN gv2 t1 ON t1.v = t0.k AND t0.v IS NULL RIGHT JOIN (SELECT k, v FROM i UNION SELECT k, v FROM p) t2 ON t2.v = ret_std(t0.k) WHERE t1.v = plone(0)
SELECT 1 FROM i t0 RIGHT JOIN (SELECT k, v FROM i UNION SELECT k, v FROM p) t1 ON t1.k = t0.k AND t1.k = plone(0)
SELECT 1 FROM p t0 LEFT JOIN (SELECT k, v FROM u UNION SELECT k, v FROM p) t1 ON t1.k = t0.v AND t0.v = stricts(2) LEFT JOIN (SELECT q.v, q.k FROM (SELECT k, count(*)::int AS v FROM i GROUP BY k) q WHERE q.v > 0) t2 ON t2.k = t0.k AND t1.v = 3
SELECT 1 FROM p t0 LEFT JOIN u t1 ON t1.k = t0.k WHERE (t0.k IN (2, 1) OR t0.k IN (2, 1))
SELECT 1 FROM rv2 t0 RIGHT JOIN (SELECT k, max(v) AS v FROM u GROUP BY k) t1 ON t1.v = t0.v
SELECT 1, (SELECT count(*) FROM p WHERE k = 1) FROM i t0 LEFT JOIN rv2 t1 ON t1.v = t0.k INNER JOIN (SELECT k, v FROM u) t2 ON t2.k = t0.k WHERE (t0.v IN (2, 1) OR t0.k = t0.k)
SELECT 1, (SELECT count(*) FROM p WHERE k = 2) FROM i t0 LEFT JOIN u t1 ON t1.k = t0.k WHERE t0.k IN (2, 3)
SELECT 1, (SELECT max(x.v) FROM i x WHERE x.k = t0.k) FROM p t0 LEFT JOIN uv t1 ON t1.k = t0.k RIGHT JOIN i t2 ON t2.k = t0.k WHERE t0.k = ret_std(t0.k)
SELECT 1, (SELECT max(x.v) FROM p x WHERE x.k = t2.k) FROM i t0 LEFT JOIN u t1 ON t1.k = plone(t0.k) INNER JOIN i t2 ON t2.k = t1.v AND t1.k = twice(t2.v)
SELECT 1, 1 FROM i t0 RIGHT JOIN uv t1 ON t1.k = t0.k LEFT JOIN p t2 ON t2.k = t0.k
SELECT 1, t0.k FROM i t0 LEFT JOIN p t1 ON t1.k = 1 RIGHT JOIN uv t2 ON t2.k = t0.k AND t1.k IN (2, 1) WHERE 2 > 3
SELECT 1, t0.k FROM p t0 LEFT JOIN uv t1 ON t1.k = t0.k
SELECT 1, t0.v FROM p t0 LEFT JOIN (SELECT k, v FROM p GROUP BY k, v) t1 ON t1.k = t0.k
SELECT j.a FROM ((SELECT k, v FROM i GROUP BY k, v) t0 FULL JOIN (SELECT k, 1 AS v FROM u) t1 ON t1.k = t0.k LEFT JOIN (SELECT max(k) AS k, min(v) AS v FROM i) t2 ON t2.k = t1.k) AS j (a, b, c, d)
SELECT j.a FROM (i t0 LEFT JOIN gv2 t1 ON t1.k = t0.k LEFT JOIN i t2 ON t2.k = ret_std(t0.k) AND one() > one()) AS j (a, b, c, d)
SELECT j.a FROM (p t0 LEFT JOIN (SELECT DISTINCT ON (k) k, v FROM u ORDER BY k, v) t1 ON t1.v = t0.v) AS j (a, b, c, d)
SELECT j.a FROM (p t0 RIGHT JOIN rv2 t1 ON t1.k = t0.v LEFT JOIN uv t2 ON t2.v = t0.v) AS j (a, b, c, d)
SELECT j.b FROM (i t0 LEFT JOIN gv2 t1 ON t1.k = t0.v) AS j (a, b, c, d)
SELECT j.b FROM (p t0 INNER JOIN u t1 ON t1.k = t0.v LEFT JOIN rv2 t2 ON t2.k = t0.k) AS j (a, b, c, d)
SELECT j.b FROM (p t0 LEFT JOIN uv t1 ON t1.k = t0.k) AS j (a, b, c, d)
SELECT j.c FROM (gv2 t0 LEFT JOIN (SELECT k, 1 AS v FROM i) t1 ON t1.v = t0.k) AS j (a, b, c, d)
SELECT j.c FROM (i t0 LEFT JOIN i t1 ON t1.k = t0.v) AS j (a, b, c, d)
SELECT j.c FROM (p t0 LEFT JOIN LATERAL (SELECT max(x.v) AS k, 1 AS v FROM i x WHERE x.k = t0.k) t1 ON t1.k = t0.k) AS j (a, b, c, d)
SELECT j.c FROM (u t0 INNER JOIN p t1 ON t1.k = t0.k) AS j (a, b, c, d)
SELECT j.d FROM ((SELECT k, v FROM i) t0 LEFT JOIN (SELECT v AS k, k AS v FROM u) t1 ON t1.k = t0.k AND (t0.v = t0.k OR t0.k = t0.k)) AS j (a, b, c, d)
SELECT j.d FROM (i t0 LEFT JOIN gv2 t1 ON t1.k = t0.k LEFT JOIN LATERAL (SELECT max(x.v) AS k, 1 AS v FROM i x WHERE x.k = t0.k) t2 ON t2.k = t0.k) AS j (a, b, c, d)
SELECT j.d FROM (p t0 FULL JOIN gv2 t1 ON t1.k = t0.k) AS j (a, b, c, d)
SELECT j.d FROM (p t0 RIGHT JOIN u t1 ON t1.v = t0.k AND EXISTS (SELECT 1 FROM p x WHERE x.v = 1) LEFT JOIN u t2 ON t2.k = t0.v) AS j (a, b, c, d)
SELECT t0.k FROM (SELECT k, max(v) AS v FROM i GROUP BY k) t0 LEFT JOIN uv t1 ON t1.k = 3 WHERE EXISTS (SELECT 1 FROM i x WHERE x.v = v)
SELECT t0.k FROM i t0 FULL JOIN (SELECT k, 1 AS v FROM p) t1 ON t1.k = t0.k WHERE (t0.k = t0.v OR t0.k = one())
SELECT t0.k FROM i t0 INNER JOIN i t1 ON t1.k = t0.k
SELECT t0.k FROM i t0 LEFT JOIN LATERAL (SELECT max(x.v) AS k, 1 AS v FROM i x WHERE x.k = t0.k) t1 ON t1.k = t0.k LEFT JOIN rv2 t2 ON t2.k = plone(t0.v)
SELECT t0.k FROM i t0 LEFT JOIN u t1 ON t1.k = t0.k WHERE t0.v = stricts(t0.v)
SELECT t0.k FROM p t0 INNER JOIN (SELECT DISTINCT ON (k) k, v FROM u ORDER BY k, v) t1 ON t1.k = t0.k FULL JOIN gv2 t2 ON t2.k = t0.k
SELECT t0.k FROM p t0 LEFT JOIN i t1 ON t1.k = t0.k
SELECT t0.k FROM p t0 RIGHT JOIN i t1 ON t1.k = t0.v AND t1.k = 1 RIGHT JOIN (SELECT k, v FROM p GROUP BY k, v) t2 ON t2.k = t0.k WHERE t0.k = t0.k
SELECT t0.k FROM uv t0 LEFT JOIN (SELECT q.k, q.v FROM (SELECT * FROM p) q) t1 ON t1.k = t0.k AND t1.k = plone(t1.k)
SELECT t0.k, (SELECT count(*) FROM p WHERE k = 1) FROM p t0 RIGHT JOIN rv2 t1 ON t1.v = t0.v AND t1.k = t0.k LEFT JOIN (SELECT k, max(v) AS v FROM u GROUP BY k) t2 ON t2.k = t1.k WHERE t0.v IN (1, 1)
SELECT t0.k, (SELECT max(x.v) FROM i x WHERE x.k = t0.k) FROM p t0 LEFT JOIN (SELECT k, v FROM p UNION SELECT k, v FROM p) t1 ON t1.v = t0.k AND 2 > ret_std(t0.v)
SELECT t0.k, (SELECT max(x.v) FROM p x WHERE x.k = t0.v) FROM p t0 LEFT JOIN p t1 ON t1.k = t0.v
SELECT t0.k, 1 FROM p t0 LEFT JOIN (SELECT q.v, q.k FROM (SELECT k, count(*)::int AS v FROM u GROUP BY k) q WHERE q.v > 0) t1 ON t1.k = t0.v AND t0.v = t1.k WHERE t0.k = 2
SELECT t0.k, 1 FROM uv t0 LEFT JOIN (SELECT max(k) AS k, min(v) AS v FROM p) t1 ON t1.v = t0.k WHERE t0.k = t0.k
SELECT t0.k, t0.k FROM i t0 LEFT JOIN u t1 ON t1.k = t0.v AND t0.v = t1.v LEFT JOIN rv2 t2 ON t2.v = t0.k WHERE (t0.k = twice(t0.k) OR t0.k = t0.v)
SELECT t0.k, t0.k FROM rv2 t0 INNER JOIN (SELECT k, v FROM i UNION ALL SELECT k, v FROM p) t1 ON t1.k = t0.k
SELECT t0.k, t1.k FROM i t0 LEFT JOIN u t1 ON t1.v = t0.k FULL JOIN u t2 ON t2.k = t1.k WHERE t0.k = plone(0)
SELECT t0.v FROM i t0 INNER JOIN gv2 t1 ON t1.v = t0.k AND t0.k = t0.v
SELECT t0.v FROM i t0 LEFT JOIN u t1 ON t1.k = t0.k LEFT JOIN (SELECT * FROM i WHERE v = 2) t2 ON t2.v = t0.k AND t0.k = loopy(1)
SELECT t0.v FROM p t0 LEFT JOIN (SELECT k, v FROM p UNION ALL SELECT k, v FROM p) t1 ON t1.k = t0.v LEFT JOIN uv t2 ON t2.k = t0.k WHERE (t2.k = 3 OR isone(t2.v))
SELECT t0.v, (SELECT count(*) FROM p WHERE k = 1) FROM (SELECT k, v FROM i UNION SELECT k, v FROM p) t0 LEFT JOIN uv t1 ON t1.k = t0.k INNER JOIN i t2 ON t2.k = t0.k WHERE t0.k IN (2, 3)
SELECT t0.v, (SELECT max(x.v) FROM i x WHERE x.k = t0.v) FROM i t0 INNER JOIN (SELECT DISTINCT k, v FROM p) t1 ON t1.k = t0.k RIGHT JOIN i t2 ON t2.v = t0.v AND t0.v = twice(t0.k) WHERE t0.k = stricts(2)
SELECT t0.v, 1 FROM (SELECT DISTINCT ON (k) k, v FROM i ORDER BY k, v) t0 FULL JOIN (SELECT * FROM p WHERE v = 1) t1 ON t1.k = t0.k WHERE t0.k = t0.v
SELECT t0.v, 1 FROM u t0 LEFT JOIN uv t1 ON t1.k = t0.k LEFT JOIN rv2 t2 ON t2.k = twice(t0.k) WHERE t0.v = plone(t0.v)
SELECT t0.v, t0.k FROM p t0 RIGHT JOIN (SELECT k + 0 AS k, v FROM p) t1 ON t1.k = t0.k
SELECT t1.k FROM (SELECT * FROM p WHERE v = 2) t0 RIGHT JOIN u t1 ON t1.k = t0.k WHERE t1.k = t0.k
SELECT t1.k FROM p t0 LEFT JOIN (SELECT k, v FROM p UNION SELECT k, v FROM p) t1 ON t1.k = t0.v LEFT JOIN rv2 t2 ON t2.k = t0.k AND isone(t0.v)
SELECT t1.k, (SELECT count(*) FROM p WHERE k = 2) FROM p t0 LEFT JOIN u t1 ON t1.k = t0.k AND t1.v = loopy(1) LEFT JOIN (SELECT k + 0 AS k, v FROM i) t2 ON t2.k = t1.v
SELECT t1.k, t0.k FROM i t0 RIGHT JOIN gv2 t1 ON t1.v = t0.k AND (t1.k = t1.v OR t1.k = 2) LEFT JOIN (SELECT k, v FROM p) t2 ON t2.v = t1.v AND EXISTS (SELECT 1 FROM p x WHERE x.k = k)
SELECT t1.v, (SELECT max(x.v) FROM p x WHERE x.k = t0.k) FROM p t0 LEFT JOIN (SELECT DISTINCT ON (k) k, v FROM u ORDER BY k, v) t1 ON t1.k = t0.k WHERE t0.v > stricts(t0.k)
SELECT t2.k, (SELECT max(x.v) FROM i x WHERE x.k = t2.v) FROM p t0 RIGHT JOIN (SELECT max(k) AS k, min(v) AS v FROM u) t1 ON t1.k = t0.k AND EXISTS (SELECT 1 FROM p x WHERE x.k = 1) FULL JOIN p t2 ON t2.k = t0.k WHERE t0.v = t0.k
SELECT gv.g, (SELECT count(*) FROM mix x JOIN mix y ON y.a = k, p z) FROM gv LEFT JOIN u ON u.k = gv.g
SELECT gv.g, (SELECT count(*) FROM mix x JOIN mix y ON y.a = u.k, p u) FROM gv LEFT JOIN u ON u.k = gv.g
SELECT gv.g, (SELECT count(*) FROM mix x JOIN mix y ON y.a = k JOIN p z ON z.k = x.a) FROM gv LEFT JOIN u ON u.k = gv.g
SELECT gv.g, (SELECT count(*) FROM p z, mix x JOIN mix y ON y.a = k) FROM gv LEFT JOIN u ON u.k = gv.g
SELECT gv.g, (SELECT count(*) FROM p x JOIN mix y ON y.a = k, mix z) FROM gv LEFT JOIN u ON u.k = gv.g
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k AND u.v IN (SELECT v FROM i)
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k AND u.v = ANY (SELECT v FROM i)
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k AND u.v < ANY (SELECT v FROM i)
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k AND (u.k, u.v) IN (SELECT k, v FROM i)
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k AND u.v + 1 IN (SELECT v FROM i)
SELECT p.v FROM p LEFT JOIN uv ON uv.k = p.k AND uv.v IN (SELECT v FROM i)
SELECT p.v FROM p LEFT JOIN gv ON gv.g = p.k AND gv.n IN (SELECT v FROM p)
SELECT p.v FROM p LEFT JOIN (SELECT k + 0 AS z, k FROM u) s ON s.k = p.k AND s.z IN (SELECT v FROM i)
SELECT p.v FROM p LEFT JOIN (u LEFT JOIN i ON i.k = u.k) ON u.k = p.k AND u.v IN (SELECT v FROM p)
SELECT p.v FROM u RIGHT JOIN p ON u.k = p.k AND u.v IN (SELECT v FROM i)
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k AND u.v NOT IN (SELECT v FROM i)
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k AND NOT u.v IN (SELECT v FROM i)
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k AND u.v = ALL (SELECT v FROM i)
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k AND (u.v IN (SELECT v FROM i) OR p.v = 1)
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k AND p.v IN (SELECT v FROM i)
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k AND u.v + p.v IN (SELECT v FROM i)
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k AND 1 IN (SELECT v FROM i)
SELECT p.v FROM p LEFT JOIN u ON u.k = p.k AND EXISTS (SELECT 1 FROM i)
WITH gv AS (SELECT v AS g FROM p) SELECT p.v FROM p LEFT JOIN u ON u.k = p.k LEFT JOIN gv ON gv.g = u.v
WITH gv AS (SELECT v AS g FROM p) SELECT p.v FROM p LEFT JOIN u ON u.k = p.k LEFT JOIN public.gv ON gv.g = u.v
WITH gv AS (SELECT v AS g FROM p) SELECT p.v FROM p LEFT JOIN u ON u.k = p.k LEFT JOIN gv x ON x.g = u.v
WITH gv AS (SELECT v AS g FROM p) SELECT p.v FROM p LEFT JOIN u ON u.k = p.k
WITH gv AS (SELECT v AS g FROM p) SELECT p.v, (SELECT count(*) FROM p q LEFT JOIN u ON u.k = q.k LEFT JOIN gv ON gv.g = u.v) FROM p
WITH u AS (SELECT v AS k FROM p) SELECT p.v FROM p LEFT JOIN uv ON uv.k = p.k LEFT JOIN u ON u.k = uv.v
WITH n AS (SELECT k AS id, v AS x FROM p) SELECT p.v FROM p LEFT JOIN (SELECT DISTINCT n.*, u.k AS uk FROM n, u) s ON s.id = p.k AND s.uk = p.k
WITH ak AS (SELECT k, v, v AS x FROM p) SELECT p.v FROM p LEFT JOIN (SELECT DISTINCT ak.*, u.k AS uk FROM ak, u) s ON s.k = p.k AND s.v = p.v AND s.uk = p.k
WITH ak AS (SELECT k, v, v AS x FROM p) SELECT p.v FROM p LEFT JOIN (SELECT DISTINCT q.*, u.k AS uk FROM (SELECT * FROM ak) q, u) s ON s.k = p.k AND s.v = p.v AND s.uk = p.k
WITH ak AS (SELECT k, v, v AS x FROM p) SELECT p.v FROM p LEFT JOIN (SELECT DISTINCT i.k, u.k AS uk FROM i, u) s ON s.k = p.k AND s.uk = p.k
WITH ak AS (SELECT k, v, v AS x FROM p) SELECT p.v FROM p LEFT JOIN (SELECT k FROM u GROUP BY k) s ON s.k = p.k
WITH gv AS (SELECT v AS g FROM p) SELECT p.v FROM p LEFT JOIN u ON u.k = p.k LEFT JOIN (SELECT * FROM gv) s ON s.g = u.v
