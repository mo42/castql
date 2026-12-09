# Window functions, QUALIFY, DISTINCT ON, WITH RECURSIVE.

query win_ranks
SELECT id, grp, row_number() OVER (PARTITION BY grp ORDER BY id) AS rn, rank() OVER (ORDER BY grp) AS rk, dense_rank() OVER (ORDER BY grp) AS dr FROM t

query win_rank_desc_nulls
SELECT id, rank() OVER (ORDER BY x DESC) AS r1, rank() OVER (ORDER BY x DESC NULLS FIRST) AS r2, rank() OVER (ORDER BY x NULLS FIRST) AS r3 FROM t

query win_percent_cume
SELECT id, percent_rank() OVER (ORDER BY grp) AS pr, cume_dist() OVER (ORDER BY grp) AS cd FROM t

query win_ntile
SELECT id, ntile(4) OVER (ORDER BY id) AS q4, ntile(10) OVER (ORDER BY id) AS q10, ntile(2) OVER (PARTITION BY grp ORDER BY id) AS q2 FROM t

query win_lag_lead
SELECT id, lag(x) OVER (ORDER BY id) AS prev, lead(x, 2) OVER (ORDER BY id) AS next2, lag(s, 1, 'none') OVER (PARTITION BY grp ORDER BY id) AS ps FROM t

query win_lag_default_widen
SELECT id, lag(x, 1, 2.7) OVER (ORDER BY id) AS l, lead(y, 1, 7) OVER (ORDER BY id) AS l2 FROM t

query win_first_last
SELECT id, first_value(x) OVER (PARTITION BY grp ORDER BY id) AS f, last_value(x) OVER (PARTITION BY grp ORDER BY id) AS l, last_value(x) OVER (PARTITION BY grp ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) AS l2, nth_value(s, 2) OVER (ORDER BY id) AS n2 FROM t

query win_running_sum
SELECT id, sum(x) OVER (ORDER BY id) AS running, count(x) OVER (ORDER BY id) AS cnt, count(*) OVER (ORDER BY id) AS cstar FROM t

query win_whole_partition
SELECT id, grp, sum(x) OVER (PARTITION BY grp) AS gs, avg(y) OVER (PARTITION BY grp) AS ga, max(s) OVER (PARTITION BY grp) AS gm, count(*) OVER () AS total FROM t

query win_range_peers
SELECT id, grp, count(*) OVER (ORDER BY grp) AS c, sum(id) OVER (ORDER BY grp RANGE BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING) AS rest FROM t

query win_rows_frame
SELECT id, sum(x) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS s3, avg(x) OVER (ORDER BY id ROWS 2 PRECEDING) AS a3, min(x) OVER (ORDER BY id ROWS BETWEEN CURRENT ROW AND 2 FOLLOWING) AS mn, max(y) OVER (ORDER BY id ROWS BETWEEN 2 FOLLOWING AND 3 FOLLOWING) AS mx FROM t

query win_rows_empty_frame
SELECT id, sum(x) OVER (ORDER BY id ROWS BETWEEN 3 PRECEDING AND 2 PRECEDING) AS s, count(x) OVER (ORDER BY id ROWS BETWEEN 3 PRECEDING AND 2 PRECEDING) AS c FROM t

query win_double_sum
SELECT id, sum(y) OVER (ORDER BY id) AS sy FROM t

query win_expr_args
SELECT id, sum(x * 2) OVER (PARTITION BY id % 2 ORDER BY id) AS s, row_number() OVER (ORDER BY x * -1, id) AS r FROM t

query win_in_expression
SELECT id, x - avg(x) OVER () AS dev, 100.0 * x / sum(x) OVER () AS pct FROM t

query win_over_aggregate
SELECT grp, sum(x) AS sx, rank() OVER (ORDER BY sum(x) DESC) AS r, sum(sum(x)) OVER () AS total FROM t GROUP BY grp

query win_named
SELECT id, row_number() OVER w AS rn, sum(x) OVER w AS s FROM t WINDOW w AS (ORDER BY id)

query win_named_refined
SELECT id, sum(x) OVER (w ORDER BY id) AS s FROM t WINDOW w AS (PARTITION BY grp)

query win_order_by_result ordered
SELECT id, row_number() OVER (ORDER BY id DESC) AS rn FROM t ORDER BY rn

query win_order_by_window ordered
SELECT id FROM t ORDER BY row_number() OVER (ORDER BY x DESC NULLS LAST)

query win_in_where error
SELECT id FROM t WHERE row_number() OVER () > 1

query win_nested error
SELECT sum(row_number() OVER ()) OVER () FROM t

query win_derived_filter
SELECT * FROM (SELECT id, grp, row_number() OVER (PARTITION BY grp ORDER BY id DESC) AS rn FROM t) s WHERE rn = 1

query win_partition_filter_pushdown
SELECT * FROM (SELECT id, grp, count(*) OVER (PARTITION BY grp) AS c FROM t) s WHERE grp = 'a'

query win_limit ordered
SELECT id, sum(x) OVER (ORDER BY id) AS s FROM t ORDER BY id LIMIT 3

query win_join
SELECT t.id, u.label, row_number() OVER (PARTITION BY t.id ORDER BY u.label) AS rn FROM t JOIN u ON t.id = u.id

query qualify_rank
SELECT id, grp, x FROM t QUALIFY rank() OVER (PARTITION BY grp ORDER BY x DESC NULLS LAST) <= 1

query qualify_alias
SELECT id, row_number() OVER (ORDER BY id) AS rn FROM t QUALIFY rn % 2 = 0

query distinct_on_order ordered
SELECT DISTINCT ON (grp) grp, id, x FROM t ORDER BY grp, x DESC NULLS LAST

query distinct_on_expr ordered
SELECT DISTINCT ON (id % 2) id % 2 AS parity, id FROM t ORDER BY id % 2, id DESC

query distinct_on_two
SELECT DISTINCT ON (u.id, u.label) u.id, u.label FROM u ORDER BY u.id, u.label

query rec_counter ordered
WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 10) SELECT n FROM r ORDER BY n

query rec_fib
WITH RECURSIVE fib(i, a, b) AS (SELECT 1, 0, 1 UNION ALL SELECT i + 1, b, a + b FROM fib WHERE i < 30) SELECT i, a FROM fib

query rec_union_distinct
WITH RECURSIVE r(n) AS (SELECT 1 UNION SELECT (n + 1) % 5 FROM r) SELECT n FROM r

query rec_graph
WITH RECURSIVE edges(a, b) AS (VALUES (1, 2), (2, 3), (3, 4), (2, 5), (6, 7)), reach(n) AS (SELECT 1 UNION SELECT b FROM edges JOIN reach ON a = n) SELECT n FROM reach

query rec_paths
WITH RECURSIVE edges(a, b) AS (VALUES (1, 2), (2, 3), (1, 3)), p(src, dst, len) AS (SELECT a, b, 1 FROM edges UNION ALL SELECT p.src, e.b, p.len + 1 FROM p JOIN edges e ON p.dst = e.a) SELECT src, dst, min(len) AS shortest, count(*) AS paths FROM p GROUP BY src, dst

query rec_widening
WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n * 2.1 FROM r WHERE n < 100) SELECT n FROM r

query rec_nullable_step
WITH RECURSIVE r(n, m) AS (SELECT 1, 1 UNION ALL SELECT n + 1, CASE WHEN n % 2 = 0 THEN NULL ELSE m END FROM r WHERE n < 6) SELECT n, m FROM r

query rec_referenced_twice
WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 4) SELECT a.n AS x, b.n AS y FROM r a JOIN r b ON a.n + 1 = b.n

query rec_not_recursive
WITH RECURSIVE r AS (SELECT id FROM t UNION SELECT id FROM u) SELECT count(*) AS n FROM r

query rec_with_seed_table
WITH RECURSIVE chain(id, depth) AS (SELECT id, 0 FROM t WHERE id = 1 UNION ALL SELECT t.id, depth + 1 FROM chain JOIN t ON t.id = chain.id + 1) SELECT * FROM chain

# ---- RANGE offsets, GROUPS, IGNORE NULLS, FILTER, DISTINCT

query win_range_offset
SELECT id, x, sum(x) OVER (ORDER BY x RANGE BETWEEN 10 PRECEDING AND CURRENT ROW) s, count(*) OVER (ORDER BY x NULLS FIRST RANGE BETWEEN 5 PRECEDING AND 15 FOLLOWING) c, sum(id) OVER (ORDER BY x DESC RANGE BETWEEN 10 PRECEDING AND 10 FOLLOWING) d FROM t ORDER BY id

query win_range_following_only
SELECT id, x, count(*) OVER (ORDER BY x RANGE BETWEEN 5 FOLLOWING AND 25 FOLLOWING) a, max(id) OVER (ORDER BY x DESC RANGE BETWEEN 30 PRECEDING AND 15 PRECEDING) b FROM t ORDER BY id

query win_range_partition
SELECT id, grp, x, sum(x) OVER (PARTITION BY grp ORDER BY x RANGE BETWEEN 100 PRECEDING AND 100 FOLLOWING) s FROM t ORDER BY id

query win_range_float
SELECT id, y, count(*) OVER (ORDER BY y RANGE BETWEEN 1.0 PRECEDING AND 1.0 FOLLOWING) c, sum(id) OVER (ORDER BY y RANGE BETWEEN 0.5 PRECEDING AND CURRENT ROW) s FROM t ORDER BY id

query win_range_int_float_offset
SELECT id, count(*) OVER (ORDER BY x RANGE BETWEEN 10.5 PRECEDING AND CURRENT ROW) c FROM t ORDER BY id

query win_range_decimal
SELECT id, price, sum(qty) OVER (ORDER BY price RANGE BETWEEN 10 PRECEDING AND 5.5 FOLLOWING) s FROM ev ORDER BY id

query win_range_dates
SELECT id, d, count(*) OVER (ORDER BY d RANGE BETWEEN INTERVAL 31 DAY PRECEDING AND CURRENT ROW) c, sum(qty) OVER (ORDER BY ts RANGE BETWEEN INTERVAL 1 MONTH PRECEDING AND INTERVAL 12 HOUR FOLLOWING) s FROM ev ORDER BY id

query win_range_two_keys error
SELECT sum(x) OVER (ORDER BY x, id RANGE BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t

query win_range_negative error
SELECT sum(x) OVER (ORDER BY x RANGE BETWEEN -1 PRECEDING AND CURRENT ROW) FROM t

query win_range_text error
SELECT count(*) OVER (ORDER BY s RANGE BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t

query win_groups
SELECT id, x, sum(id) OVER (ORDER BY x GROUPS BETWEEN 1 PRECEDING AND CURRENT ROW) g, count(*) OVER (ORDER BY grp GROUPS BETWEEN CURRENT ROW AND 1 FOLLOWING) h, min(id) OVER (ORDER BY grp DESC GROUPS BETWEEN 2 PRECEDING AND 1 PRECEDING) k, max(id) OVER (ORDER BY grp GROUPS BETWEEN 1 FOLLOWING AND UNBOUNDED FOLLOWING) m FROM t ORDER BY id

query win_groups_partition
SELECT id, b, grp, count(*) OVER (PARTITION BY b ORDER BY grp GROUPS 1 PRECEDING) c FROM t ORDER BY id

query win_groups_no_order
SELECT id, count(*) OVER (GROUPS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t ORDER BY id

query win_range_no_order error
SELECT count(*) OVER (RANGE BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t

query win_ignore_nulls
SELECT id, last_value(x IGNORE NULLS) OVER (ORDER BY id) lv, first_value(y IGNORE NULLS) OVER (ORDER BY id ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING) fv, lag(x IGNORE NULLS) OVER (ORDER BY id) lg, lead(s, 2 IGNORE NULLS) OVER (ORDER BY id) ld, nth_value(grp, 2 IGNORE NULLS) OVER (ORDER BY id DESC) nv FROM t ORDER BY id

query win_ignore_nulls_default
SELECT id, first_value(x IGNORE NULLS) OVER (ORDER BY id DESC) a, lag(y, 1, -9.0 IGNORE NULLS) OVER (ORDER BY id) b, lead(x, 0 IGNORE NULLS) OVER (ORDER BY id) c FROM t ORDER BY id

query win_ignore_nulls_outside error
SELECT first_value(x) IGNORE NULLS OVER (ORDER BY id) FROM t

query win_respect_nulls
SELECT id, lag(x RESPECT NULLS) OVER (ORDER BY id) a FROM t ORDER BY id

query win_filter
SELECT id, count(*) FILTER (WHERE x > 15) OVER (ORDER BY id) cf, sum(x) FILTER (WHERE b) OVER () sf, max(id) FILTER (WHERE grp = 'a') OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) mf, avg(y) FILTER (WHERE id > 2) OVER (PARTITION BY grp) af FROM t ORDER BY id

query win_distinct
SELECT id, count(DISTINCT grp) OVER (ORDER BY id) cd, sum(DISTINCT x % 20) OVER () sd, count(DISTINCT b) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) cb FROM t ORDER BY id

query win_distinct_rt
SELECT id, sum(DISTINCT y) OVER () sa, avg(DISTINCT x // 20) OVER (ORDER BY id) av, product(DISTINCT id % 3) FILTER (WHERE id > 1) OVER (ORDER BY id) pr FROM t ORDER BY id

query win_filter_rt
SELECT id, median(x) FILTER (WHERE id <> 4) OVER (ORDER BY id) m, arg_max(s, x) FILTER (WHERE b) OVER () a FROM t ORDER BY id
