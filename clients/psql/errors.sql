-- Error positions: psql prints the statement line an error points into, with a caret.
CREATE TABLE d (
    id nosuchtype
);
CREATE TABLE t (a int, b text);
SELECT nope FROM t;
SELECT a,
       b
FROM t
WHERE a + 'x'::text > 1;
SELECT a, count(*) FROM t;
SELECT * FROM t WHERE count(*) > 1;
SELEC 1;
SELECT 1 FROM;
INSERT INTO t (a, a) VALUES (1, 2);
SELECT -b FROM t;
ALTER TABLE t ALTER COLUMN a SET DEFAULT 'x';
SELECT a, b IN (1, 2) FROM t;
SELECT 1
UNION
SELECT 1, 2;
SELECT a, FROM t;
SELECT CASE WHEN a > 1 THEN END FROM t;
SELECT sum(a) OVER w FROM t;
INSERT INTO t SELECT 'x';
CREATE TABLE u (a int, b varchar(0));
SELECT nextval('nosuch');
CREATE FUNCTION f() RETURNS int LANGUAGE sql AS $$
  SELECT a
  FROM nosuch
$$;
