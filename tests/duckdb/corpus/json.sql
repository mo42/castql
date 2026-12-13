# DuckDB's JSON type and functions: ->, ->>, json_extract & co., to_json,
# json_object, casts and the json_group_* aggregates.

query jf_type
SELECT j, typeof(j) AS t, j::VARCHAR AS v, typeof(j::VARCHAR) AS tv FROM (SELECT '{"a": {"b": [1, 2.50, {"c": "x"}]}, "d": null}'::JSON AS j)

query jf_arrows
SELECT j->'a' AS a, j->'$.a.b[2]' AS b2, j->>'$.a.b[2].c' AS c, j->'a'->'b'->0 AS z, j->'a'->'b'->>-1 AS last, j->'d' AS d, j->>'d' AS ds, j->'zz' AS missing, j->>'a' || 'x' AS cat, typeof(j->'a') AS t1, typeof(j->>'a') AS t2 FROM (SELECT '{"a": {"b": [1, 2.50, {"c": "x"}]}, "d": null}'::JSON AS j)

query jf_extract_paths
SELECT json_extract(j, 'a') AS key, json_extract(j, '/a/b/1') AS ptr, json_extract(j, '$.a.b[#-1]') AS from_end, json_extract(j, ['a', 'd']) AS many, json_extract_string(j, '$.a.b[0]') AS s, json_extract(j, 'a.b') AS dotted_key, json_extract('[1, 2]', 0) AS idx, json_extract('[1, 2]', '0') AS key0 FROM (SELECT '{"a": {"b": [1, 2, 3]}, "d": "x"}'::JSON AS j)

query jf_wildcards
SELECT json_extract(j, '$.a[*]') AS all_a, json_extract(j, '$.a[*].b') AS bs, json_extract_string(j, '$.a[*].c') AS cs, json_extract(j, '$.o.*') AS vals, json_extract(j, '$..b') AS deep, json_extract(j, '$.zz[*]') AS none FROM (SELECT '{"a": [{"b": 1, "c": "x"}, {"b": 2}], "o": {"p": true, "q": [1]}}'::JSON AS j)

query jf_inspect
SELECT json_type(j) AS t, json_type(j, 'b') AS tb, json_type(j, '$.b[1]') AS tb1, json_type(j, 'n') AS tn, json_type(j, 'neg') AS tneg, json_type(j, 'big') AS tbig, json_type(j, 'zz') AS tmissing, json_valid(j) AS v, json_array_length(j, 'b') AS len, json_array_length(j) AS len0, json_keys(j) AS k, json_keys(j, 'o') AS ko, json_exists(j, '$.o.x') AS e1, json_exists(j, '$.o.zz') AS e2 FROM (SELECT '{"b": [1, 2.5, "s", true, null, {}], "n": null, "neg": -5, "big": 123456789012345678901234567890, "o": {"x": 1}}'::JSON AS j)

query jf_valid
SELECT json_valid('{"a": 1}') AS a, json_valid('{x') AS b, json_valid('[1,]') AS c, json_valid('01') AS d, json_valid('') AS e, json_valid('1 2') AS f, json_valid(' 1e5 ') AS g, json_valid(NULL) AS h

query jf_contains
SELECT json_contains('{"a":{"b":1,"c":2}}', '{"b":1}') AS a, json_contains('[1,[2,3]]', '[2]') AS b, json_contains('[1,2]', '3') AS c, json_contains('{"a":"x"}', '"x"') AS d, json_contains('[1,2]', '[2,1]') AS e, json_contains('[{"a":1,"b":2}]', '{"a":1}') AS f

query jf_build
SELECT json_object('a', 1, 'b', 'x', 'c', [1, 2], 'd', {'e': 2.5}, 'n', NULL) AS o, json_array(1, 'a', NULL, true) AS arr, json_object() AS eo, json_array() AS ea, json_object('j', '{"x": 1}'::JSON, 's', '{"x": 1}') AS mixed

query jf_to_json
SELECT to_json({'a': [1, NULL], 'b': DATE '2024-01-01', 'c': TIMESTAMP '2024-01-01 10:00:00', 'd': INTERVAL 1 DAY}) AS s, to_json('a"b') AS q, json_quote('x') AS q2, to_json(1.50) AS dec, to_json(1e20::DOUBLE) AS big, to_json(-0.0::DOUBLE) AS negz, to_json(1e-7::DOUBLE) AS small, to_json(MAP {'k': 1}) AS m, to_json(NULL::INT) AS n, to_json(true) AS b, to_json(12345678901234567890::HUGEINT) AS h

query jf_casts_to
SELECT {'x': 1}::JSON AS s, [1, 2]::JSON AS l, 3::JSON AS i, '  { "a" :  1 }  '::JSON AS kept, '1.50'::JSON AS num, CAST('true' AS JSON) AS b

query jf_casts_from
SELECT '{"a": 1, "b": "x"}'::JSON::STRUCT(a INT, b VARCHAR) AS st, '{"a": 1}'::JSON::MAP(VARCHAR, INT) AS m, '"x"'::JSON::VARCHAR AS raw, '42'::JSON::INT + 1 AS n, '[1, "2"]'::JSON::INTEGER[] AS l, json_extract('{"a": 1}', 'a')::INT + 1 AS e, ('{"d": "2024-01-02"}'::JSON->'d')::DATE AS d

query jf_minify
SELECT json('{"b":1,  "a":[ 1.0e2, 2.50, "é" ]}') AS m, json('{"a":1,"a":2}') AS dup, json(' true ') AS t, json_pretty('{"a":[1,{"b":2}],"c":{}}') AS p, json_pretty('[]') AS pe

query jf_merge_patch
SELECT json_merge_patch('{"a":1,"b":2}', '{"b":null,"c":3}') AS a, json_merge_patch('{"a":{"x":1},"b":2}', '{"a":{"y":2},"c":[1]}', '{"b":null}') AS b, json_merge_patch('1', '{"a":null}') AS c, json_merge_patch('{"a":1}', '[1]') AS d

query jf_transform
SELECT json_transform('{"a":"1", "b": [1,"x"]}', '{"a":"INTEGER", "b": ["VARCHAR"], "c": "DATE"}') AS t, from_json('[1,2]', '["DOUBLE"]') AS f

query jf_nested_output
SELECT [j, j] AS l, {'k': j} AS s, json_extract(j, '$.*') AS vals FROM (SELECT '{"a": 1, "b": [true]}'::JSON AS j)

query jf_group
SELECT k, json_group_array(x) AS a, json_group_object(n, x) AS o FROM (VALUES (1, 'a', 1), (1, 'b', NULL), (2, 'c', 3)) t(k, n, x) GROUP BY k

query jf_group_empty
SELECT json_group_array(x) AS a FROM (SELECT 1 AS x WHERE false)

query jf_columns
SELECT id, j->>'name' AS name, (j->'n')::INT * 2 AS n2, json_extract_string(j, '$.tags[0]') AS tag FROM (VALUES (1, '{"name": "ann", "n": 3, "tags": ["x"]}'), (2, '{"name": null, "n": 5, "tags": []}'), (3, NULL)) t(id, j) WHERE j IS NULL OR j->>'name' IS NULL OR j->>'name' <> 'zz'

query jf_compare
SELECT j = '{"a":1}' AS eq, j::VARCHAR || 'x' AS cat, length(j) AS len, upper(j) AS up, (j->'k') = '"v"' AS quoted, j->>'k' = 'v' AS unquoted FROM (SELECT '{"a": 1, "k": "v"}'::JSON AS j)

query jf_order_group
SELECT j, count(*) AS n FROM (VALUES ('{"a":1}'::JSON), ('[1]'::JSON), ('{"a":1}'::JSON)) t(j) GROUP BY j ORDER BY j

query jf_read_json_type
SELECT mixed, typeof(mixed) AS t, mixed->>0 AS first FROM 'seeds/files/people.ndjson'

query jf_malformed error
SELECT 'x'::JSON AS j

query jf_extract_malformed error
SELECT json_extract('{x', 'a') AS j

query jf_bad_path error
SELECT json_extract('{}', '$.') AS j

query jf_arrow_lambda error
SELECT list_transform([1], x -> x + 1) AS l

query json_structure_basic
SELECT json_structure('{"a": 1, "b": [1, 2.5], "c": {"d": "x", "e": null}, "f": true, "g": [], "h": [{"x":1},{"y":"z"}], "i": 12345678901234567890, "k": -1}') AS s

query json_structure_merge
SELECT j, json_structure(j) AS s FROM (VALUES ('[1, "a"]'), ('null'), ('"x"'), ('[{"a":1},{"a":"b"}]'), ('[[1],[2.5]]'), ('[]'), ('{}'), ('1.0'), ('[1, null]'), ('[1, -1]'), ('[true, 1]'), ('[{"a":[1]},{"a":{"b":1}}]'), ('{"a":1,"a":2}'), ('{"a":1,"a":"x"}'), ('[99999999999999999999]'), ('[{}, {"a":1}]'), ('[{"a":null},{"a":[1]}]'), ('[{"a":{}},{"a":{"b":1}}]'), ('[{"b":1,"a":2},{"a":3,"c":4}]'), ('{"a\"b":1}'), ('[[1],[1,"x"]]'), (NULL)) v(j)

query json_structure_type
SELECT typeof(json_structure('1')) AS t, json_structure(NULL) AS n

query json_structure_bad error
SELECT json_structure('bad')

query json_path_filter error
SELECT json_extract('{"a":[{"b":1},{"b":2}]}', '$.a[?(@.b == 2)]')

query json_path_filter_arrow error
SELECT '{"a":[1]}'::JSON->'$.a[?(@==1)]'

query json_serialize_sql_basic
SELECT json_serialize_sql('SELECT 1') AS a, json_serialize_sql('SELECT a + 1 AS b FROM t WHERE c > 2') AS b

query json_serialize_sql_column
SELECT q, json_serialize_sql(q) AS s FROM (VALUES ('SELECT 42'), ('SELECT * FROM x ORDER BY 1'), (NULL)) v(q)

query json_serialize_sql_bad
SELECT json_serialize_sql('SELEC 1') AS s

query json_dates_detect
SELECT * FROM read_json('seeds/files/dates.ndjson')

query json_dates_types
SELECT typeof(a) AS a, typeof(c) AS c, typeof(e) AS e, typeof(g) AS g, typeof(h) AS h, typeof(k) AS k, typeof(l) AS l, typeof(m) AS m, typeof(n) AS n, typeof(o) AS o, typeof(p) AS p, typeof(q) AS q, typeof(r) AS r FROM read_json('seeds/files/dates.ndjson') LIMIT 1

query json_dates_formats
SELECT a, b, c, e, g, h, typeof(a) AS ta, typeof(e) AS te FROM read_json('seeds/files/dates.ndjson', dateformat = '%m/%d/%Y', timestampformat = '%d-%m-%Y %H:%M:%S')

query json_dates_format_names
SELECT b, d, typeof(b) AS tb, typeof(d) AS td FROM read_json('seeds/files/dates.ndjson', date_format = '%Y/%m/%d')

query json_dates_format_month_names
SELECT d, typeof(d) AS t FROM read_json('seeds/files/dates.ndjson', dateformat = '%b %d, %Y')

query json_dates_columns
SELECT * FROM read_json('seeds/files/dates.ndjson', columns = {a: 'DATE', c: 'TIMESTAMP'}, dateformat = '%m/%d/%Y', timestampformat = '%d-%m-%Y %H:%M:%S')

query json_dates_columns_slash
SELECT * FROM read_json('seeds/files/dates.ndjson', columns = {i: 'TIMESTAMP'}, timestampformat = '%d/%m/%Y %H:%M')

query json_dates_tz_format
SELECT h, typeof(h) AS t FROM read_json('seeds/files/dates.ndjson', timestampformat = '%Y-%m-%d %H:%M:%S.%f%z')

query json_dates_columns_bad error
SELECT * FROM read_json('seeds/files/dates.ndjson', columns = {k: 'DATE'})
