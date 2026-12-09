# Subqueries in expressions: uncorrelated and correlated.

query sq_scalar_uncorrelated
SELECT id, x, (SELECT max(w) FROM u) AS mw FROM t

query sq_scalar_arith
SELECT id, x - (SELECT min(w) FROM u) / 10 AS d FROM t

query sq_scalar_in_where
SELECT id FROM t WHERE x > (SELECT avg(w) FROM u) / 10

query sq_scalar_empty
SELECT id, (SELECT w FROM u WHERE w > 1000) AS none FROM t

query sq_scalar_too_many_rows error
SELECT id, (SELECT w FROM u) AS w FROM t

query sq_scalar_correlated_agg
SELECT id, (SELECT sum(w) FROM u WHERE u.id = t.id) AS sw FROM t

query sq_scalar_count_bug
SELECT id, (SELECT count(*) FROM u WHERE u.id = t.id) AS n FROM t

query sq_scalar_count_expr
SELECT id, (SELECT count(w) + 1 FROM u WHERE u.id = t.id) AS n FROM t

query sq_scalar_correlated_row
SELECT id, (SELECT label FROM u WHERE u.id = t.id AND u.w < 201) AS l FROM t

query sq_scalar_correlated_outer_in_select
SELECT id, (SELECT max(w) + t.id FROM u WHERE u.id = t.id) AS v FROM t

query sq_scalar_correlated_multi_key
SELECT t.id, (SELECT count(*) FROM u WHERE u.id = t.id AND u.label = t.s) AS n FROM t

query sq_scalar_correlated_expr_key
SELECT id, (SELECT max(w) FROM u WHERE u.id = t.id + 1) AS nxt FROM t

query sq_scalar_order_by_limit
SELECT id, (SELECT label FROM u ORDER BY w DESC LIMIT 1) AS top FROM t

query sq_scalar_in_agg_query
SELECT grp, sum(x) AS sx, (SELECT count(*) FROM u) AS nu FROM t GROUP BY grp

query sq_scalar_correlated_on_group_key
SELECT grp, (SELECT count(*) FROM t AS t2 WHERE t2.grp = t.grp) AS n FROM t GROUP BY grp

query sq_scalar_in_having
SELECT grp, count(*) AS n FROM t GROUP BY grp HAVING count(*) >= (SELECT count(*) FROM u WHERE w > 150)

query sq_scalar_order_by ordered
SELECT id FROM t ORDER BY (SELECT max(w) FROM u WHERE u.id = t.id) DESC NULLS LAST, id

query sq_in_uncorrelated
SELECT id FROM t WHERE id IN (SELECT id FROM u)

query sq_not_in_nonnull
SELECT id FROM t WHERE id NOT IN (SELECT id FROM u)

query sq_not_in_nullable_values
SELECT id FROM t WHERE x NOT IN (SELECT w / 10 FROM u)

query sq_in_select_nullable
SELECT id, x IN (SELECT w / 10 FROM u) AS i, x NOT IN (SELECT w / 10 FROM u) AS ni FROM t

query sq_in_select_empty
SELECT id, x IN (SELECT w FROM u WHERE false) AS i FROM t

query sq_in_null_operand
SELECT id, NULL::BIGINT IN (SELECT id FROM u) AS i FROM t

query sq_in_correlated
SELECT id FROM t WHERE x IN (SELECT w / 10 FROM u WHERE u.id <= t.id)

query sq_in_correlated_select
SELECT id, s IN (SELECT label FROM u WHERE u.id = t.id) AS i FROM t

query sq_in_widening
SELECT id FROM t WHERE y IN (SELECT id FROM u)

query sq_in_distinct
SELECT id FROM t WHERE id IN (SELECT DISTINCT id FROM u)

query sq_in_or
SELECT id FROM t WHERE id IN (SELECT id FROM u WHERE w > 150) OR x IS NULL

query sq_in_two_columns error
SELECT id FROM t WHERE id IN (SELECT id, w FROM u)

query sq_exists_uncorrelated
SELECT id FROM t WHERE EXISTS (SELECT 1 FROM u WHERE w > 600)

query sq_exists_uncorrelated_empty
SELECT id FROM t WHERE EXISTS (SELECT 1 FROM u WHERE w > 6000)

query sq_exists_correlated
SELECT id FROM t WHERE EXISTS (SELECT * FROM u WHERE u.id = t.id)

query sq_not_exists_correlated
SELECT id FROM t WHERE NOT EXISTS (SELECT * FROM u WHERE u.id = t.id)

query sq_exists_non_equi
SELECT id FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.w > t.x * 10)

query sq_exists_in_select
SELECT id, EXISTS (SELECT 1 FROM u WHERE u.id = t.id) AS e, NOT EXISTS (SELECT 1 FROM u WHERE u.id = t.id) AS ne FROM t

query sq_exists_or
SELECT id FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.id = t.id) OR grp = 'c'

query sq_exists_global_agg
SELECT id FROM t WHERE EXISTS (SELECT count(*) FROM u WHERE u.id = t.id)

query sq_exists_correlated_join
SELECT id FROM t WHERE EXISTS (SELECT 1 FROM u JOIN u AS v ON u.id = v.id WHERE v.label <> u.label AND u.id = t.id)

query sq_exists_grouped_having
SELECT id FROM t WHERE EXISTS (SELECT u.id FROM u WHERE u.id = t.id GROUP BY u.id HAVING count(*) > 1)

query sq_nested_uncorrelated
SELECT id FROM t WHERE id IN (SELECT id FROM u WHERE w > (SELECT min(w) FROM u))

query sq_nested_correlated_inner
SELECT id FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.id = t.id AND u.w = (SELECT max(w) FROM u AS v WHERE v.id = u.id))

query sq_in_derived_table
SELECT * FROM (SELECT id, (SELECT count(*) FROM u WHERE u.id = t.id) AS n FROM t) s WHERE n > 0

query sq_in_cte
WITH m AS (SELECT max(w) AS mw FROM u) SELECT id FROM t WHERE x * 10 < (SELECT mw FROM m)

query sq_from_model
SELECT id FROM t WHERE id IN (SELECT id FROM inner_join)

query sq_union_in_subquery
SELECT id FROM t WHERE id IN (SELECT id FROM u UNION SELECT 6)

query sq_scalar_cross_type
SELECT id, (SELECT max(y) FROM t AS t2 WHERE t2.grp = t.grp) AS my FROM t

query sq_in_aggregate_arg
SELECT grp, count(CASE WHEN id IN (SELECT id FROM u) THEN 1 END) AS hits FROM t GROUP BY grp

query sq_scalar_correlated_in_aggregate_arg
SELECT sum((SELECT count(*) FROM u WHERE u.id = t.id)) AS n FROM t

query sq_scalar_in_aggregate_arg_global
SELECT max(x * (SELECT count(*) FROM u)) AS m FROM t
