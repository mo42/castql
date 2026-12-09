# Joins.

query inner_join
SELECT t.id, u.label, x + w AS z FROM t JOIN u ON t.id = u.id

query left_join
SELECT t.id, u.label, u.w FROM t LEFT JOIN u ON u.id = t.id

query left_join_residual
SELECT t.id, u.label FROM t LEFT JOIN u ON u.id = t.id AND u.w > 150

query left_join_where_on_right
SELECT t.id FROM t LEFT JOIN u ON u.id = t.id WHERE u.id IS NULL

query join_using
SELECT id, grp, label FROM t JOIN u USING (id)

query left_using_star
SELECT * FROM t LEFT JOIN u USING (id)

query cross_join
SELECT t.id AS a, u.id AS b FROM t CROSS JOIN u WHERE t.id + u.id = 8

query theta_join
SELECT t.id AS a, u.id AS b FROM t JOIN u ON u.w > t.x * 10

query comma_join
SELECT t.id, u.label FROM t, u WHERE t.id = u.id

query self_join
SELECT a.id AS a, b.id AS b FROM t a JOIN t b ON a.grp = b.grp AND a.id < b.id

query multi_join
SELECT t.id, u.label, v.label AS l2 FROM t JOIN u ON u.id = t.id LEFT JOIN u v ON v.id = u.id + 1

query nested_join
SELECT t.id, j.label FROM t JOIN (u JOIN e ON u.id = e.id) j ON true

query join_expression_keys
SELECT t.id, u.id AS uid FROM t JOIN u ON t.id + 1 = u.id - 0

query join_mixed_types
SELECT t.id FROM t JOIN u ON t.y = u.id

query right_join
SELECT t.id, u.label FROM t RIGHT JOIN u ON t.id = u.id

query full_join
SELECT t.id, u.label FROM t FULL JOIN u ON t.id = u.id

query right_join_residual
SELECT t.id AS a, u.id AS b, u.label FROM t RIGHT JOIN u ON t.id = u.id AND t.x > 15

query right_join_where
SELECT u.id, t.s FROM t RIGHT JOIN u ON t.id = u.id WHERE u.w > 150

query right_join_using_star
SELECT * FROM t RIGHT JOIN u USING (id)

query full_join_null_keys
SELECT t.id AS a, u.id AS b FROM t FULL JOIN u ON t.x * 10 = u.w

query full_join_using
SELECT id, t.grp, u.label FROM t FULL OUTER JOIN u USING (id)

query full_join_using_star
SELECT * FROM t FULL JOIN u USING (id)

query full_join_theta
SELECT t.id AS a, u.id AS b FROM t FULL JOIN u ON u.w > t.x * 10

query full_join_agg
SELECT count(*) AS n, count(t.id) AS nt, count(u.id) AS nu FROM t FULL JOIN u ON t.id = u.id

query full_join_limit
SELECT count(*) AS n FROM (SELECT t.id, u.id AS b FROM t FULL JOIN u ON t.id = u.id LIMIT 7) s

query natural_join
SELECT * FROM t NATURAL JOIN u

query natural_join_none_common error
SELECT count(*) AS n FROM (SELECT id AS a FROM t) x NATURAL JOIN (SELECT id AS b FROM u) y

query right_then_left
SELECT t.id AS a, u.id AS b, v.label AS c FROM t RIGHT JOIN u ON t.id = u.id LEFT JOIN u AS v ON v.id = t.id

query is_distinct_from
SELECT id, x IS DISTINCT FROM 20 AS d, x IS NOT DISTINCT FROM NULL AS n FROM t

query is_true_false
SELECT id, b IS TRUE AS t1, b IS NOT TRUE AS t2, b IS FALSE AS f1, b IS NOT FALSE AS f2 FROM t

query join_on_not_distinct
SELECT t.id AS a, u.id AS b FROM t JOIN u ON t.x * 10 IS NOT DISTINCT FROM u.w
