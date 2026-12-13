query oj_left_both_in
SELECT * FROM range(5) a(x) LEFT JOIN range(5) b(y) ON a.x <= b.y AND a.x + b.y IN (SELECT z * 3 FROM range(4) c(z))

query oj_right_both_scalar
SELECT * FROM range(4) a(x) RIGHT JOIN range(5) b(y) ON b.y > (SELECT count(*) FROM range(6) c(z) WHERE z < a.x) + 1

query oj_full_both_exists
SELECT * FROM range(4) a(x) FULL JOIN range(1, 6) b(y) ON a.x = b.y - 1 AND EXISTS (SELECT 1 FROM range(3) c(z) WHERE z = b.y - a.x * 2)

query oj_full_both_only
SELECT * FROM range(3) a(x) FULL JOIN range(3) b(y) ON (SELECT max(z) FROM range(4) c(z) WHERE z <= a.x + b.y) = 2

query oj_left_tables
SELECT t.id, u.label FROM t LEFT JOIN u ON u.id = t.id AND u.w > (SELECT min(w) FROM u u2 WHERE u2.id = t.id) - t.id

query oj_left_nulls
SELECT t.id, u.id AS uid FROM t LEFT JOIN u ON u.w < t.x * 20 AND t.x IN (SELECT x FROM t t3 WHERE t3.id <> u.id)

query oj_full_dup_matches
SELECT a.x, b.y FROM range(3) a(x) FULL JOIN (VALUES (1), (1), (2), (5)) b(y) ON a.x = b.y AND a.x + b.y NOT IN (SELECT 4)

query oj_full_agg ordered
SELECT count(*) AS n, count(x) AS nx, count(y) AS ny FROM range(6) a(x) FULL JOIN range(6) b(y) ON a.x = b.y AND a.x * b.y > (SELECT avg(z) FROM range(10) c(z))

query oj_left_nested_star
SELECT * FROM t LEFT JOIN u ON t.id = u.id AND (SELECT count(*) FROM u u3 WHERE u3.label LIKE t.grp || '%' OR u3.w = u.w) > 0

query oj_semi_left_only
SELECT * FROM range(3) a(x) SEMI JOIN range(3) b(y) ON x = y AND x IN (SELECT 1)

query corr_full_join_count
SELECT x, (SELECT count(*) FROM range(3) b(y) FULL JOIN range(3) c(z) ON y = z AND y < a.x) AS n FROM range(4) a(x)

query corr_full_join_values
SELECT x, (SELECT list(coalesce(y, -z) ORDER BY coalesce(y, -z)) FROM range(3) b(y) FULL JOIN range(3) c(z) ON y = z + a.x) AS l FROM range(3) a(x)

query corr_full_join_both_sides
SELECT x FROM range(5) a(x) WHERE EXISTS (SELECT 1 FROM (SELECT y FROM range(4) b(y) WHERE y > a.x) b FULL JOIN (SELECT z FROM range(4) c(z) WHERE z < a.x) c ON y = z WHERE y IS NULL)

query corr_full_join_tables
SELECT id, (SELECT count(u.id) FROM u FULL JOIN t t2 ON u.id = t2.id AND t2.x > t.x) AS n FROM t
