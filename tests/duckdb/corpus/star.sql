# Star expressions: * EXCLUDE / REPLACE / RENAME / ILIKE and COLUMNS(...),
# and other query syntax: SEMI / ANTI joins, ANY / ALL, TRY_CAST, #n.

query star_replace
SELECT * REPLACE (x + 1 AS x, upper(s) AS s) FROM t ORDER BY id

query star_replace_qualified
SELECT t.* REPLACE (x * 2 AS x) FROM t ORDER BY id

query star_replace_missing error
SELECT * REPLACE (1 AS zz) FROM t

query star_rename
SELECT * RENAME (x AS xx, s AS label) FROM t ORDER BY id

query star_exclude_replace
SELECT * EXCLUDE (grp, b) REPLACE (y * 10 AS y) FROM t ORDER BY id

query star_ilike
SELECT * ILIKE '%D' FROM t ORDER BY id

query columns_regex
SELECT COLUMNS('^[xy]$') FROM t ORDER BY id

query columns_in_agg
SELECT max(COLUMNS('x|y')) FROM t

query columns_star
SELECT COLUMNS(*) FROM t ORDER BY id

query columns_star_exclude
SELECT min(COLUMNS(* EXCLUDE (grp, s, b))) FROM t

query columns_list
SELECT COLUMNS(['id', 'x']) FROM t ORDER BY id

query columns_lambda
SELECT COLUMNS(lambda c: c LIKE '%d' OR c = 'x') FROM t ORDER BY id

query columns_expr
SELECT COLUMNS('(x|y)') + 1 FROM t ORDER BY id

query columns_nomatch error
SELECT COLUMNS('nomatch') FROM t

query columns_where
SELECT id FROM t WHERE COLUMNS('^x$') > 15 ORDER BY id

query semi_join
SELECT * FROM t SEMI JOIN u ON t.id = u.id ORDER BY id

query anti_join
SELECT * FROM t ANTI JOIN u ON t.id = u.id ORDER BY id

query semi_join_using
SELECT id, x FROM t SEMI JOIN u USING (id) ORDER BY id

query join_without_on error
SELECT * FROM t JOIN u

query any_subquery
SELECT id, x > ANY (SELECT x FROM t WHERE id < 3) AS a, x = ANY (SELECT x FROM t WHERE id > 4) AS b, x < SOME (SELECT 25) AS c FROM t ORDER BY id

query all_subquery
SELECT id, x > ALL (SELECT x FROM t WHERE id < 3) AS a, x <> ALL (SELECT x FROM t WHERE id > 4) AS b, x >= ALL (SELECT x FROM t WHERE false) AS c FROM t ORDER BY id

query any_all_where
SELECT id FROM t WHERE x >= ALL (SELECT x FROM t WHERE x IS NOT NULL) OR x < ANY (SELECT 15) ORDER BY id

query any_nulls
SELECT id, x > ANY (SELECT y FROM t) AS a, x < ALL (SELECT y FROM t) AS b FROM t ORDER BY id

query try_cast
SELECT TRY_CAST('x' AS INT) a, TRY_CAST('12' AS INT) b, TRY_CAST(300 AS TINYINT) c, TRY_CAST('2024-13-01' AS DATE) d, TRY_CAST('1.234' AS DECIMAL(3,2)) e, TRY_CAST('123.4' AS DECIMAL(3,2)) f, TRY_CAST(1e30 AS BIGINT) g, TRY_CAST(NULL AS INT) h, TRY_CAST(3.7 AS INT) i

query try_cast_columns
SELECT s, TRY_CAST(s AS INT) AS i, TRY_CAST(x AS TINYINT) AS t, TRY_CAST(y * 1000 AS TINYINT) AS u FROM t ORDER BY id

query try_cast_text
SELECT TRY_CAST(txt AS DATE) AS d, TRY_CAST(k AS VARCHAR) AS v FROM str ORDER BY k

query union_by_name
SELECT 1 AS a, 'x' AS b UNION ALL BY NAME SELECT 'y' AS b, 2.5 AS c

query union_by_name_distinct
SELECT * FROM (SELECT id, grp FROM t UNION BY NAME SELECT grp, id FROM t UNION BY NAME SELECT 7 AS id, 'z' AS extra) ORDER BY id, grp NULLS LAST

query union_by_name_case
SELECT 1 AS a UNION BY NAME SELECT 1 AS A

query lateral_project
SELECT id, z FROM t, LATERAL (SELECT t.x + 1 AS z) ORDER BY id

query lateral_filter
SELECT t.id, l.label FROM t, LATERAL (SELECT u.label FROM u WHERE u.id = t.id) l ORDER BY t.id, l.label

query lateral_cross_join
SELECT t.id, l.a, l.b FROM t CROSS JOIN LATERAL (SELECT t.x * 2 AS a, t.id + 100 AS b) l ORDER BY t.id

query lateral_join_on
SELECT t.id, l.label FROM t JOIN LATERAL (SELECT u.label, u.id FROM u WHERE u.id <= t.id) l ON l.id = t.id - 1 ORDER BY t.id, l.label

query lateral_left_join
SELECT t.id, l.label, l.w FROM t LEFT JOIN LATERAL (SELECT u.label, t.x AS w FROM u WHERE u.id = t.id) l ON true ORDER BY t.id, l.label

query lateral_left_join_on
SELECT t.id, l.label FROM t LEFT JOIN LATERAL (SELECT u.label, u.w FROM u WHERE u.id = t.id) l ON l.w > 150 ORDER BY t.id, l.label
