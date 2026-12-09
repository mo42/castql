# Queries targeting the optimizer: results must not change under rewrites.

query fold_true_filter
SELECT id FROM t WHERE 1 = 1 AND id > 2

query fold_false_filter
SELECT id FROM t WHERE 1 = 2 OR false

query fold_null_filter
SELECT id FROM t WHERE NULL

query fold_false_global_agg
SELECT count(*) AS n, sum(x) AS s FROM t WHERE false

query fold_false_grouped_agg
SELECT grp, count(*) AS n FROM t WHERE false GROUP BY grp

query fold_arith
SELECT id, 2 * 3 + 1 AS k, 'a' || 'b' AS ab FROM t WHERE x > 5 * 2

query fold_overflow_kept error
SELECT 9223372036854775807 + 1 AS z

query fold_case
SELECT id, CASE WHEN false THEN 'x' WHEN 1 < 2 THEN 'y' ELSE 'z' END AS c FROM t

query fold_coalesce
SELECT id, coalesce(NULL, x, 0) AS c, coalesce(1, x) AS d FROM t

query push_comma_multi
SELECT t.id, u.label, v.w AS w2 FROM t, u, u AS v WHERE t.id = u.id AND u.id = v.id AND v.w > 150

query push_through_derived
SELECT * FROM (SELECT id, x * 2 AS x2 FROM t) s WHERE x2 > 30

query push_through_cte
WITH s AS (SELECT id, grp FROM t) SELECT a.id FROM s a JOIN s b ON a.grp = b.grp WHERE a.id < b.id

query push_through_group_key
SELECT grp, sum(x) AS sx FROM t GROUP BY grp HAVING grp = 'a'

query push_not_through_agg_value
SELECT grp, sum(x) AS sx FROM t GROUP BY grp HAVING sum(x) > 40

query push_through_union
SELECT * FROM (SELECT id, x FROM t UNION ALL SELECT id, w FROM u) s WHERE x > 15

query push_through_union_null_col
SELECT * FROM (SELECT id, NULL AS v FROM t UNION ALL SELECT id, w FROM u) s WHERE v IS NULL

query push_not_through_limit ordered
SELECT * FROM (SELECT id FROM t ORDER BY id LIMIT 2) s WHERE id > 1

query push_through_distinct
SELECT * FROM (SELECT DISTINCT grp FROM t) s WHERE grp = 'b'

query left_to_inner
SELECT t.id, u.label FROM t LEFT JOIN u ON u.id = t.id WHERE u.w > 150

query left_to_inner_is_not_null
SELECT t.id, u.w FROM t LEFT JOIN u ON u.id = t.id WHERE u.w IS NOT NULL

query left_kept_coalesce
SELECT t.id, u.w FROM t LEFT JOIN u ON u.id = t.id WHERE coalesce(u.w, 0) = 0

query left_kept_or
SELECT t.id, u.w FROM t LEFT JOIN u ON u.id = t.id WHERE u.w > 150 OR t.id = 3

query left_on_left_only
SELECT t.id, u.label FROM t LEFT JOIN u ON u.id = t.id AND t.x > 15

query left_on_right_only
SELECT t.id, u.label FROM t LEFT JOIN u ON u.id = t.id AND u.label <> 'two'

query left_where_left_only
SELECT t.id, u.label FROM t LEFT JOIN u ON u.id = t.id WHERE t.grp = 'a'

query left_chain_to_inner
SELECT t.id, u.label, v.label AS l2 FROM t LEFT JOIN u ON u.id = t.id LEFT JOIN u AS v ON v.id = u.id WHERE v.w > 0

query nested_left_null_side
SELECT t.id, u.label FROM t LEFT JOIN u ON u.id = t.id WHERE u.label IS NULL OR u.label = 'one'

query union_null_both_sides
SELECT NULL AS v UNION ALL SELECT NULL

query union_null_then_text
SELECT id, NULL AS v FROM t UNION ALL SELECT id, label FROM u

query cte_two_refs_different_cols
WITH s AS (SELECT * FROM t) SELECT a.x, b.s FROM s a JOIN s b ON a.id = b.id + 1

query cte_count_only
WITH s AS (SELECT * FROM t WHERE x > 10) SELECT count(*) AS n FROM s a, s b

query cte_unused
WITH s AS (SELECT * FROM t), v AS (SELECT * FROM s) SELECT 1 AS one

query cte_chain_join
WITH a AS (SELECT id, x FROM t), b AS (SELECT id, x * 2 AS x2 FROM a), c AS (SELECT * FROM b WHERE x2 > 30) SELECT * FROM c JOIN b USING (id)
