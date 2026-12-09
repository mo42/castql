# hash(), COLLATE, frame EXCLUDE, string_agg as a window function,
# subqueries in JOIN ... ON, correlated subqueries under LIMIT, DISTINCT
# and set operations.

query hash_ints
SELECT hash(1) AS a, hash(-1) AS b, hash(0) AS c, hash(1::TINYINT) AS d, hash(-5::SMALLINT) AS e, hash(1::HUGEINT) AS f, hash(-1::HUGEINT) AS g, hash(1::UBIGINT) AS h, hash(200::UTINYINT) AS i

query hash_types
SELECT hash('a') AS a, hash('') AS b, hash('hello world, longer string here') AS c, hash(NULL) AS d, hash(1.5) AS e, hash(1.5::DOUBLE) AS f, hash(-0.0::DOUBLE) AS g, hash('nan'::DOUBLE) AS h, hash(true) AS i, hash(DATE '2020-01-01') AS j, hash(TIMESTAMP '2020-01-01 01:02:03') AS k, hash(TIME '01:00:00') AS l, hash(INTERVAL 25 HOUR) AS m, hash(INTERVAL 30 DAY) AS n, hash(123456789012345678901234567890::DECIMAL(38,0)) AS o, hash(-5::DECIMAL(4,1)) AS p, hash(12.5::DECIMAL(12,3)) AS q

query hash_multi
SELECT hash(1, 2) AS a, hash(1, 'x', NULL, 2.5) AS b, hash(NULL, NULL) AS c

query hash_cols
SELECT id, hash(id, s) AS h, hash(x) AS hx, hash(y) AS hy, hash(b) AS hb, hash(s) AS hs FROM t

query coll_values
SELECT * FROM (VALUES (1, 'b'), (2, 'A'), (3, 'a'), (4, 'B'), (5, 'é'), (6, 'E'), (7, NULL), (8, 'Ébc'), (9, 'ebc')) v(id, x)

query coll_compare
SELECT id, x COLLATE NOCASE = 'a' AS eq, x COLLATE NOCASE < 'C' AS lt, x COLLATE NOACCENT = 'e' AS na, x COLLATE NOACCENT.NOCASE = 'EBC' AS both, x COLLATE NOCASE <> 'A' AS ne FROM coll_values

query coll_literals
SELECT 'a' COLLATE NOCASE = 'A' AS a, 'b' COLLATE NOCASE < 'A' AS b, 'é' COLLATE NOACCENT = 'e' AS c, 'Ab' COLLATE NOCASE AS d, 'a' COLLATE NOCASE || 'B' = 'AB' AS e, 'x' COLLATE C = 'X' AS f

query coll_where
SELECT id, x FROM coll_values WHERE x COLLATE NOCASE IN ('a', 'e')

query coll_like_between
SELECT id FROM coll_values WHERE x COLLATE NOCASE LIKE 'a' OR x COLLATE NOCASE BETWEEN 'ea' AND 'ed'

query coll_order ordered
SELECT x FROM coll_values ORDER BY x COLLATE NOCASE, id

query coll_order_noaccent ordered
SELECT x FROM coll_values ORDER BY x COLLATE NOACCENT, x

query coll_group
SELECT x COLLATE NOCASE AS k, count(*) AS n, min(id) AS m FROM coll_values GROUP BY 1

query coll_distinct
SELECT DISTINCT x COLLATE NOCASE AS x FROM coll_values

query coll_minmax
SELECT min(x COLLATE NOCASE) AS lo, max(x COLLATE NOCASE) AS hi, count(DISTINCT x COLLATE NOCASE) AS n, count(DISTINCT x COLLATE NOACCENT.NOCASE) AS n2 FROM coll_values

query coll_propagate
SELECT id FROM (SELECT id, x COLLATE NOCASE AS y FROM coll_values) WHERE y = 'a' OR upper(y) = 'b'

query coll_join
SELECT a.id, b.id AS id2 FROM coll_values a JOIN coll_values b ON a.x COLLATE NOCASE = b.x WHERE a.id <> b.id

query coll_window
SELECT id, row_number() OVER (PARTITION BY x COLLATE NOCASE ORDER BY id) AS rn FROM coll_values

query coll_union
SELECT x COLLATE NOCASE AS y FROM coll_values UNION SELECT 'A'

query coll_mixed error
SELECT x COLLATE NOCASE = x COLLATE NOACCENT FROM coll_values

query coll_non_text error
SELECT 1 COLLATE NOCASE

query strip_accents_fn
SELECT strip_accents('éàüñçÅØßæœ') AS a, strip_accents(x) AS b FROM (VALUES ('Ébc'), ('x'), (NULL)) v(x)

query excl_values
SELECT * FROM (VALUES (1, 10, 5), (2, 10, NULL), (3, 20, 7), (4, 30, 1), (5, 30, 2), (6, 30, NULL), (7, 40, 3)) v(i, k, x)

query excl_current_row
SELECT i, sum(i) OVER w AS s, count(*) OVER w AS c, min(x) OVER w AS mn, first_value(i) OVER w AS f, last_value(i) OVER w AS l, nth_value(i, 2) OVER w AS n FROM excl_values WINDOW w AS (ORDER BY k ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING EXCLUDE CURRENT ROW)

query excl_group
SELECT i, sum(i) OVER w AS s, count(x) OVER w AS c, max(x) OVER w AS mx, first_value(i) OVER w AS f, last_value(i) OVER w AS l, nth_value(i, 2) OVER w AS n FROM excl_values WINDOW w AS (ORDER BY k ROWS BETWEEN 2 PRECEDING AND 2 FOLLOWING EXCLUDE GROUP)

query excl_ties
SELECT i, sum(i) OVER w AS s, avg(x) OVER w AS a, first_value(i) OVER w AS f, last_value(i) OVER w AS l FROM excl_values WINDOW w AS (ORDER BY k RANGE BETWEEN 10 PRECEDING AND CURRENT ROW EXCLUDE TIES)

query excl_no_others
SELECT i, sum(i) OVER (PARTITION BY k % 20 ORDER BY i ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE NO OTHERS) AS s FROM excl_values

query excl_inline
SELECT i, sum(x) OVER (ORDER BY i ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW) AS s, first_value(x IGNORE NULLS) OVER (ORDER BY i ROWS BETWEEN 1 PRECEDING AND 2 FOLLOWING EXCLUDE CURRENT ROW) AS f, row_number() OVER (ORDER BY i ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW) AS rn FROM excl_values

query excl_named_refined
SELECT i, sum(i) OVER (w ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE GROUP) AS s FROM excl_values WINDOW w AS (PARTITION BY i % 2 ORDER BY k)

query excl_star
SELECT * EXCLUDE (x) FROM excl_values

query sagg_running
SELECT i, string_agg(i::VARCHAR) OVER (ORDER BY i) AS a, string_agg(x::VARCHAR, '|') OVER (ORDER BY i ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS b FROM excl_values

query sagg_partition
SELECT i, string_agg(i::VARCHAR, '-') OVER (PARTITION BY k) AS a, listagg(i::VARCHAR, ';') OVER () AS b, group_concat(k::VARCHAR) OVER (ORDER BY k) AS c FROM excl_values

query sagg_order_distinct
SELECT i, string_agg(i::VARCHAR, '-' ORDER BY i DESC) OVER (ORDER BY i) AS a, string_agg(DISTINCT k::VARCHAR, ',') OVER (ORDER BY i) AS b, string_agg(x::VARCHAR, ',' ORDER BY x NULLS FIRST, i) OVER (ORDER BY k ROWS BETWEEN 1 PRECEDING AND 2 FOLLOWING EXCLUDE CURRENT ROW) AS c FROM excl_values

query sagg_filter
SELECT i, string_agg(i::VARCHAR, ',') FILTER (WHERE x > 2) OVER (ORDER BY i) AS a FROM excl_values

query join_on_scalar
SELECT * FROM range(3) a(x) JOIN range(3) b(y) ON a.x = (SELECT max(y) FROM range(3) c(y))

query join_on_exists_left
SELECT * FROM range(4) a(x) LEFT JOIN range(4) b(y) ON a.x = b.y AND EXISTS (SELECT 1 FROM range(2) c(z) WHERE z = a.x)

query join_on_in_right
SELECT * FROM range(4) a(x) RIGHT JOIN range(4) b(y) ON a.x = b.y AND b.y IN (SELECT z * 2 FROM range(3) c(z))

query join_on_both_sides
SELECT * FROM range(4) a(x) JOIN range(4) b(y) ON a.x < b.y AND b.y = (SELECT max(z) FROM range(5) c(z) WHERE z <= a.x + 1)

query join_on_left_correlated
SELECT * FROM range(4) a(x) LEFT JOIN range(4) b(y) ON a.x = b.y AND b.y = (SELECT max(z) FROM range(5) c(z) WHERE z <= a.x + 1)

query join_on_full
SELECT * FROM range(3) a(x) FULL JOIN range(3) b(y) ON a.x = b.y AND a.x <> (SELECT min(z) FROM range(2) c(z))

query join_on_tables
SELECT t.id, u.* FROM t JOIN u ON t.id = u.id AND t.x > (SELECT avg(x) FROM t)

query corr_limit
SELECT x, (SELECT y FROM range(5) b(y) WHERE y > a.x ORDER BY y LIMIT 1) AS nxt FROM range(5) a(x)

query corr_limit_offset_desc
SELECT x, (SELECT y FROM range(6) b(y) WHERE y <> a.x ORDER BY y DESC LIMIT 1 OFFSET 1) AS v FROM range(4) a(x)

query corr_limit_exists
SELECT id FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.id <= t.id ORDER BY u.id LIMIT 2)

query corr_limit_in
SELECT id, grp FROM t WHERE id IN (SELECT id FROM t t2 WHERE t2.grp IS NOT DISTINCT FROM t.grp ORDER BY id LIMIT 1)

query corr_distinct
SELECT x, (SELECT count(*) FROM (SELECT DISTINCT y % (a.x + 1) FROM range(6) b(y))) AS c FROM range(4) a(x)

query corr_distinct_in
SELECT x FROM range(6) a(x) WHERE x IN (SELECT DISTINCT y * a.x FROM range(3) b(y))

query corr_union
SELECT x, (SELECT sum(v) FROM (SELECT a.x AS v UNION ALL SELECT a.x * 10 UNION ALL SELECT y FROM range(2) b(y))) AS s FROM range(3) a(x)

query corr_union_distinct
SELECT x, (SELECT count(*) FROM (SELECT a.x % 2 UNION SELECT y FROM range(2) b(y) WHERE y < a.x)) AS c FROM range(4) a(x)

query corr_except_intersect
SELECT x, EXISTS (SELECT y FROM range(4) b(y) EXCEPT SELECT a.x) AS e, EXISTS (SELECT y FROM range(4) b(y) INTERSECT SELECT a.x) AS i FROM range(5) a(x)

query corr_agg_inequality
SELECT x, (SELECT max(z) FROM range(5) c(z) WHERE z <= a.x + 1) AS m, (SELECT count(*) FROM range(5) c(z) WHERE z < a.x) AS n FROM range(4) a(x)

query corr_agg_null_outer
SELECT id, (SELECT count(*) FROM t t2 WHERE t2.x IS NOT DISTINCT FROM t.x OR t2.x > t.x) AS n FROM t

query corr_window
SELECT x, (SELECT max(r) FROM (SELECT row_number() OVER (ORDER BY y) + a.x AS r FROM range(3) b(y))) AS m FROM range(3) a(x)

query corr_left_join
SELECT x, (SELECT count(c.z) FROM range(3) b(y) LEFT JOIN range(3) c(z) ON y = z AND z < a.x) AS n FROM range(4) a(x)

query corr_group_by
SELECT x, (SELECT max(c) FROM (SELECT y % 2 AS g, count(*) AS c FROM range(6) b(y) WHERE y >= a.x GROUP BY g)) AS m FROM range(4) a(x)

query join_on_lateral_limit
SELECT a.x, l.y FROM range(3) a(x), LATERAL (SELECT y FROM range(10) b(y) WHERE y > a.x ORDER BY y LIMIT 2) l

query lateral_global_agg
SELECT a.x, l.s, l.c FROM range(4) a(x), LATERAL (SELECT sum(y) AS s, count(*) AS c FROM range(5) b(y) WHERE y < a.x) l

query lateral_left_distinct
SELECT a.x, l.v FROM range(4) a(x) LEFT JOIN LATERAL (SELECT DISTINCT y % 2 AS v FROM range(4) b(y) WHERE y < a.x) l ON true
