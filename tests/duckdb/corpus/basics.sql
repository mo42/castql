# Projection, filtering, expressions, NULL semantics, ordering, limits.

query filter_basic
SELECT id, x FROM t WHERE x > 15 AND id < 6

query null_arith
SELECT id, x + 1 AS x1, x * y AS xy, x // 3 AS xd, x % 7 AS xm, x / 4 AS xf FROM t

query is_null
SELECT id FROM t WHERE x IS NULL OR s IS NULL OR b IS NULL

query three_valued_logic
SELECT id, (x > 15 AND b) AS c1, (x > 15 OR b) AS c2, NOT b AS c3 FROM t

query null_literals
SELECT id, x + NULL AS a, NULL AND b AS c, NULL OR b AS d, x = NULL AS e FROM t

query case_expr
SELECT id, CASE WHEN x IS NULL THEN 'none' WHEN x >= 40 THEN 'big' ELSE 'small' END AS c,
       CASE grp WHEN 'a' THEN 1 WHEN 'b' THEN 2 END AS g FROM t

query coalesce_nullif
SELECT id, COALESCE(x, -1) AS x, COALESCE(s, grp, 'z') AS s, NULLIF(x, 20) AS n FROM t

query in_list
SELECT id FROM t WHERE grp IN ('a', 'c') OR id NOT IN (1, 2, 3, 4)

query between
SELECT id FROM t WHERE x BETWEEN 20 AND 50 AND y NOT BETWEEN 0 AND 3

query like_patterns
SELECT id FROM t WHERE s LIKE 'ba%' OR s LIKE '_u_' OR s ILIKE 'FOO'

query order_nulls_default ordered
SELECT id, x FROM t ORDER BY x, id

query order_desc_nulls_default ordered
SELECT id, x FROM t ORDER BY x DESC, id

query order_nulls_explicit ordered
SELECT id, y FROM t ORDER BY y NULLS FIRST, id

query order_hidden_key ordered
SELECT id FROM t ORDER BY y DESC NULLS LAST, id

query order_by_position_alias ordered
SELECT id AS k, x * 2 AS dbl FROM t ORDER BY 2 DESC NULLS LAST, k

query order_by_all ordered
SELECT grp, id FROM t ORDER BY ALL

query limit_offset ordered
SELECT id FROM t ORDER BY id LIMIT 2 OFFSET 3

query limit_zero
SELECT id FROM t LIMIT 0

query limit_in_subquery
SELECT count(*) AS n FROM (SELECT id FROM t ORDER BY id LIMIT 4) s

query distinct_one
SELECT DISTINCT grp FROM t

query distinct_multi
SELECT DISTINCT grp, b FROM t

query no_from
SELECT 1 + 2 AS three, 'x' AS s, NULL AS n, 7 // 2 AS q, 7 / 2 AS f

query star
SELECT * FROM u WHERE w > 150

query star_exclude
SELECT * EXCLUDE (s, b) FROM t

query qualified_star
SELECT u.*, t.x FROM t JOIN u ON t.id = u.id

query where_alias
SELECT x + 1 AS y1 FROM t WHERE y1 > 20

query values_list
SELECT * FROM (VALUES (1, 'a'), (2, 'b'), (3, NULL)) v(n, s) WHERE n > 1

query values_widening
SELECT * FROM (VALUES (1), (2.5)) v(n)

query derived_table
SELECT d.g, d.n FROM (SELECT grp AS g, COUNT(*) AS n FROM t GROUP BY grp) AS d WHERE d.n > 1

query cte_chain
WITH a AS (SELECT id, x FROM t WHERE x IS NOT NULL), b AS (SELECT id, x * 2 AS x2 FROM a)
SELECT a.id, x, x2 FROM a JOIN b ON a.id = b.id

query cte_used_twice
WITH a AS (SELECT id, grp FROM t) SELECT x.id AS i, y.id AS j FROM a x JOIN a y ON x.grp = y.grp AND x.id < y.id

query read_csv_path
SELECT count(*) AS n FROM 'seeds/u.csv'

query read_csv_function
SELECT max(w) AS m FROM read_csv('seeds/u.csv')

query chain_model
SELECT COUNT(*) AS n, COUNT(grp) AS ng FROM distinct_one

query chain_two_models
SELECT f.id FROM filter_basic f JOIN is_null n ON f.id = n.id

query duplicate_names_renamed
SELECT 1 AS x, 2 AS x, 3 AS x_1, id AS x FROM t
