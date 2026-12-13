# LIST, STRUCT and MAP: literals, text, comparisons, functions, list() /
# array_agg, UNNEST and lambdas.

query nest_list_literals
SELECT [1, 2, 3] AS l, [1, NULL] AS n, [] AS e, ['a', 'b c', '', NULL, 'NULL', 'x,y', 'it''s'] AS s, [[1], [2, 3], NULL] AS ll, [1, 2.5] AS dec, [DATE '2024-01-02'] AS d, [1.5::DOUBLE, 2] AS f, [true, NULL] AS b

query nest_struct_literals
SELECT {'a': 1, 'b': 'x y', 'c': NULL} AS s, {'k': [1, 2], 'n': {'x': 'q'}} AS deep, struct_pack(p := 1, q := 'z') AS sp, {'a b': 1, 'it''s': 'q''s'} AS odd

query nest_map_literals
SELECT MAP {'k': 1, 'j': NULL} AS m, MAP {1: 'one', 2: 'two'} AS m2, map([1, 2], ['x', 'y']) AS m3, MAP {} AS empty_map

query nest_subscripts
SELECT [1, 2, 3][2] AS a, [1, 2, 3][-1] AS b, [1, 2, 3][5] AS c, [1, 2, 3][0] AS d, [1, 2, 3][2:3] AS e, [1, 2, 3][:2] AS f, [1, 2, 3][2:] AS g, [1, 2, 3][-2:] AS h, [1, 2, 3][3:1] AS i, 'hello'[2] AS j, 'hello'[2:4] AS k

query nest_field_access
SELECT s.a, s['b'], (s).c, struct_extract(s, 'a') AS e, s.c.d FROM (SELECT {'a': 1, 'b': 'x', 'c': {'d': 2.5}} AS s)

query nest_map_access
SELECT m['k'] AS a, m['zz'] AS b, map_extract(m, 'k') AS c, element_at(m, 'nope') AS d, map_keys(m) AS e, map_values(m) AS f, cardinality(m) AS g, map_contains(m, 'k') AS h FROM (SELECT MAP {'k': 10, 'j': 20} AS m)

query nest_compare
SELECT [1, 2] < [1, 3] AS a, [1, 2] < [1, 2, 0] AS b, [NULL] = [NULL] AS c, [1] < [NULL] AS d, {'a': 1} = {'a': 1} AS e, [1, 2] = [1, 2] AS f, ['b'] > ['a', 'z'] AS g, MAP {'a': 1} = MAP {'a': 1} AS h

query nest_cast
SELECT CAST([1, 2] AS DOUBLE[]) AS a, [1, 2]::VARCHAR AS b, CAST({'a': 1} AS STRUCT(a VARCHAR)) AS c, [1, NULL]::BIGINT[] AS d, CAST(MAP {'a': 1} AS MAP(VARCHAR, DOUBLE)) AS e, typeof([1, 2]) AS t1, typeof({'a': 1, 'b c': 'x'}) AS t2, typeof(MAP {'a': [1]}) AS t3

query nest_len
SELECT len([1, 2]) AS a, length([1, NULL, 3]) AS b, array_length([]) AS c, len(NULL::INT[]) AS d, cardinality(MAP {'a': 1}) AS e

query nest_len_map error
SELECT len(MAP {'a': 1}) AS e

query nest_contains_position
SELECT list_contains([1, 2], 2) AS a, list_contains([1, NULL], NULL) AS b, list_has(['a'], 'b') AS c, array_contains([1.5, 2], 2) AS d, list_position([1, 2], 3) AS e, list_position([1, NULL], NULL) AS f, list_indexof(['x', 'y'], 'y') AS g, contains([1, 2, 3], 3) AS h

query nest_concat_append
SELECT list_concat([1], NULL) AS a, list_concat(NULL::INT[], NULL::INT[]) AS b, [1] || [2, 3] AS c, list_append(NULL::INT[], 1) AS d, list_prepend(1, [2]) AS e, array_cat([1], [2.5]) AS f, list_append([[1]], [2]) AS g

query nest_sort_reverse
SELECT list_sort([3, NULL, 1]) AS a, list_sort([3, NULL, 1], 'DESC') AS b, list_reverse_sort([3, NULL, 1]) AS c, list_sort([3, NULL, 1], 'ASC', 'NULLS FIRST') AS d, list_reverse([1, 2, NULL]) AS e, array_sort(['b', 'a', 'C']) AS f, list_sort([[2], [1, 5], [1]]) AS g

query nest_distinct_unique
SELECT list_sort(list_distinct([3, 1, 3, NULL, 2, 1])) AS a, list_unique([1, 1, NULL]) AS b, list_sort(array_distinct(['b', 'a', 'b'])) AS c

query nest_list_aggs
SELECT list_sum([1, 2, NULL]) AS a, list_avg([1, 2]) AS b, list_min(['b', 'a']) AS c, list_max([1.5, 3]) AS d, list_count([1, NULL]) AS e, list_sum([]::INT[]) AS f, list_first([3, 4]) AS g, list_last([3, 4]) AS h, list_aggregate([1, 2], 'sum') AS i, list_sum([1.5, 2]) AS j, list_min([NULL::INT]) AS k

query nest_to_string_flatten
SELECT array_to_string([1, NULL, 3], '-') AS a, list_string_agg(['a', 'b']) AS b, flatten([[1], [2, NULL], NULL]) AS c, flatten([['a'], []]) AS d

query nest_has_any_all
SELECT list_has_any([1, 2], [2, 3]) AS a, list_has_any([1], [5]) AS b, list_has_all([1, 2], [2]) AS c, list_has_all([1], [1, 9]) AS d

query nest_range_split
SELECT range(3) AS a, range(1, 5, 2) AS b, generate_series(1, 3) AS c, range(5, 1, -2) AS d, string_split('a,b,,c', ',') AS e, string_split('', ',') AS f, string_split('abc', '') AS g, regexp_split_to_array('a1b22c', '[0-9]+') AS h, str_split('x y', ' ') AS i

query nest_lambdas
SELECT list_transform([1, 2, 3], lambda x: x * 10) AS a, list_filter([1, 2, 3], lambda x: x > 1) AS b, list_reduce([1, 2, 3], lambda a, b: a + b) AS c, list_transform([5, 6], lambda x, i: x + i) AS d, list_transform(['a', NULL], lambda s: upper(s)) AS e, list_filter([1, NULL, 3], lambda x: x IS NOT NULL) AS f, list_transform([[1, 2], [3]], lambda l: len(l)) AS g, apply([1], lambda x: x || '!') AS h

query nest_lambda_columns
SELECT id, list_transform([1, 2], lambda v: v * x) AS a, list_filter([5, 15, 25], lambda v: v > x) AS b FROM t WHERE x IS NOT NULL

query nest_lambda_shadow
SELECT x, list_transform([1, 2], lambda x: x + 1) AS a, list_transform([[1, 2], [3]], lambda l: list_transform(l, lambda y: y * x)) AS b FROM t WHERE x IS NOT NULL

query nest_reduce_initial
SELECT list_reduce([1, 2, 3], lambda acc, x: acc * x, 10) AS a, list_reduce(['a', 'b'], lambda acc, x: acc || x, '>') AS b, list_reduce([]::INT[], lambda acc, x: acc + x, 7) AS c

query nest_reduce_empty error
SELECT list_reduce([]::INT[], lambda acc, x: acc + x) AS a

query nest_list_agg
SELECT grp, list(x ORDER BY id) AS xs, array_agg(s ORDER BY id DESC) AS ss, list(DISTINCT b ORDER BY b) AS bs FROM t GROUP BY grp

query nest_list_agg_global
SELECT list(id ORDER BY id) AS ids, array_agg(y ORDER BY id) AS ys, list(id) FILTER (WHERE x > 100) AS none FROM t

query nest_list_agg_nested
SELECT list([id, x] ORDER BY id) AS pairs, list({'id': id, 's': s} ORDER BY id) AS structs FROM t

query nest_list_agg_empty
SELECT list(id) AS l FROM t WHERE id < 0

query nest_group_by_list
SELECT l, count(*) AS n FROM (SELECT CASE WHEN id % 2 = 0 THEN [1, 2] ELSE [3] END AS l FROM t) GROUP BY l

query nest_distinct_order
SELECT DISTINCT l FROM (VALUES ([2, 1]), ([1]), ([2, 1]), (NULL), ([1, NULL])) v(l) ORDER BY l

query nest_order_by_struct
SELECT s FROM (VALUES ({'a': 2, 'b': 'x'}), ({'a': 1, 'b': 'z'}), ({'a': 1, 'b': 'y'})) v(s) ORDER BY s DESC

query nest_join_on_list
SELECT a.k, b.v FROM (VALUES ([1, 2], 'a'), ([3], 'b')) a(k, n) JOIN (VALUES ([1, 2], 10), ([4], 20)) b(k, v) ON a.k = b.k

query nest_unnest_select
SELECT unnest([1, 2, 3]) AS x

query nest_unnest_columns
SELECT id, unnest(l) AS v, unnest(['a', 'b']) AS w FROM (VALUES (1, [10, 20, 30]), (2, []), (3, NULL), (4, [7])) t(id, l)

query nest_unnest_agg
SELECT g, unnest(list(id ORDER BY id)) AS y FROM (SELECT id, grp AS g FROM t) GROUP BY g

query nest_unnest_expr
SELECT unnest([1, 2]) * 10 + 1 AS a

query nest_unnest_from
SELECT * FROM unnest([3, 4, NULL]) AS u(v)

query nest_unnest_lateral
SELECT t.id, u.v FROM (VALUES (1, [10, 20]), (2, [5]), (3, [])) t(id, l), unnest(t.l) AS u(v)

query nest_unnest_lateral_join
SELECT t.id, v FROM (VALUES (1, ['a', 'b']), (2, ['c'])) t(id, l) CROSS JOIN unnest(t.l) AS u(v)

query nest_unnest_where
SELECT x FROM (SELECT unnest(range(10)) AS x) WHERE x % 3 = 0

query nest_unnest_split
SELECT k, unnest(string_split(txt, ' ')) AS word FROM str

query nest_unnest_struct_list
SELECT e.id, e.s FROM (SELECT unnest([{'id': 1, 's': 'a'}, {'id': 2, 's': 'b'}]) AS e)

query nest_unnest_null
SELECT unnest(NULL) AS x

query nest_cte_lists
WITH w AS (SELECT grp, list(id ORDER BY id) AS ids FROM t GROUP BY grp) SELECT grp, len(ids) AS n, ids[1] AS first_id, list_sum(ids) AS total FROM w

query nest_case_coalesce
SELECT coalesce(NULL::INT[], [1]) AS a, CASE WHEN id > 2 THEN [id] ELSE [] END AS b, nullif([1], [1]) AS c FROM t WHERE id <= 3

query nest_struct_of_lists
SELECT {'ids': list(id ORDER BY id), 'n': count(*)} AS s FROM t

query nest_correlated
SELECT id, (SELECT list(u.v ORDER BY u.v) FROM (VALUES (1), (2), (3)) u(v) WHERE u.v <= t.id) AS l FROM t WHERE id <= 3

query nest_window_list
SELECT id, list(id) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) AS w FROM t

query nest_type_error error
SELECT [1, 2] + 1 AS a

query nest_bad_field error
SELECT ({'a': 1}).b AS x

query nest_map_dup_key error
SELECT MAP {'a': 1, 'a': 2} AS m

# Nested Parquet: DuckDB's files, pyarrow's (several row groups, data
# page v2, zstd, required members), and castql's own intermediate files.

query nest_pq_read
SELECT * FROM pq_nest

query nest_pq_columns
SELECT id, ls, l[1] AS first, s.b, m['z'] AS z, len(ll) AS n FROM pq_nest WHERE id > 1

query nest_pq_unnest
SELECT id, unnest(l) AS v FROM pq_nest

query nest_pq_arrow
SELECT * FROM pq_arrow_nest

query nest_pq_arrow_agg
SELECT count(*) AS n, sum(len(tags)) AS tags, sum(pt.x) AS xs, count(pt.y[1]) AS ys, sum(kv['a']) AS a, count(kv) AS kvs, sum(list_sum(req)) AS r FROM pq_arrow_nest

query nest_pq_arrow_filter
SELECT id, tags, kv FROM pq_arrow_nest WHERE list_contains(tags, 't2') AND id < 100

query nest_pq_base
SELECT id, l, s, m, ll, ls, [s] AS ls2, {'x': l, 'y': m} AS sm, [[{'k': 'v'}]] AS deep, CAST(NULL AS INT[]) AS nl, [1.5::DECIMAL(4,1)] AS dl, [true, NULL] AS bl, [DATE '2024-01-01', NULL] AS dt, [TIMESTAMP '2024-01-01 10:00:00'] AS ts, MAP {1: [2]} AS mi FROM pq_nest

query nest_pq_roundtrip
SELECT * FROM nest_pq_base

query nest_pq_agg_base
SELECT grp, list(id ORDER BY id) AS ids, list(s ORDER BY id) AS ss FROM t GROUP BY grp

query nest_pq_agg_ref
SELECT grp, ids, ss, unnest(ids) AS one FROM nest_pq_agg_base

query nest_text_quoting
SELECT [TIME '10:00'] AS a, [INTERVAL 1 HOUR, INTERVAL 1 DAY] AS b, [-1.5::DOUBLE, 'nan'::DOUBLE] AS c, {'a': TIMESTAMP '2024-01-01 00:00:00'} AS d, MAP {TIME '10:00': 1} AS e, ['(x)', ' a', 'x:y', 'a b'] AS f, [DATE '2024-02-03'] AS g

query nest_pq_big_base
SELECT i, CASE WHEN i % 5 = 0 THEN NULL ELSE range(i % 4) END AS l, {'a': i::VARCHAR, 'b': [i % 3]} AS s FROM range(300000) t(i) WHERE i % 7 <> 0

query nest_pq_big_ref
SELECT count(*) AS n, sum(list_sum(l)) AS ls, count(l) AS nl, sum(len(l)) AS ln, count(s.a) AS sa, sum(s.b[1]) AS sb, max(l) AS mx FROM nest_pq_big_base

# List comprehensions, unnest of structs, recursive unnest.

query nest_comprehension
SELECT [x * 2 FOR x IN [1, 2, 3]] AS a, [x FOR x IN [1, 2, 3, 4] IF x % 2 = 0] AS b, [upper(s) FOR s IN ['a', NULL]] AS c, [x + i FOR x, i IN [10, 20]] AS d, [i FOR x, i IN [5, 6, 7] IF x > 5] AS e, [[y * 10 FOR y IN x] FOR x IN [[1], [2, 3]]] AS f

query nest_comprehension_columns
SELECT id, [v * x FOR v IN [1, 2] IF v <= id] AS a FROM t WHERE x IS NOT NULL

query nest_comprehension_literal_list
SELECT [1, 2] AS l, [[1, 2], [3]] AS ll, [x FOR x IN [[1], []] IF len(x) > 0] AS ne

query nest_unnest_struct
SELECT unnest({'a': 1, 'b': 'x'}), 5 AS z

query nest_unnest_struct_alias
SELECT unnest({'a': 1, 'b': 'x'}) AS ignored

query nest_unnest_struct_column
SELECT id, unnest(s) FROM (SELECT id, {'g': grp, 'v': x} AS s FROM t)

query nest_unnest_recursive
SELECT unnest([[1, 2], [3]], recursive := true) AS v, 1 AS k

query nest_unnest_recursive_structs
SELECT unnest([{'a': [1], 'b': 2}, {'a': [], 'b': 3}], recursive := true)

query nest_unnest_max_depth
SELECT unnest([[[1], [2]], [[3]]], max_depth := 2) AS v

# castql stores INTERVALs in 16 bytes (lossless); DuckDB sees those inside
# lists as BLOBs, so only the query reading them back is compared.
query nest_pq_interval_base xfail
SELECT [INTERVAL 1 DAY, INTERVAL '2 hours 3 minutes', NULL] AS iv, {'d': INTERVAL 3 MONTH} AS s

query nest_pq_interval_ref
SELECT iv, s.d, iv[1] + DATE '2024-01-31' AS t FROM nest_pq_interval_base
