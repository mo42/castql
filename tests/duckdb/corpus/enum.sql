query enum_literal
SELECT 'ok'::ENUM('sad','ok','happy') AS e, typeof('ok'::ENUM('sad','ok','happy')) AS t, 'x'::ENUM('it''s','x') AS q, typeof('x'::ENUM('it''s','x')) AS qt

query enum_order ordered
SELECT e, e = 'ok' AS is_ok, e < 'happy' AS lt_text, e || '!' AS c, length(e) AS n, upper(e) AS u FROM (SELECT unnest(['happy','sad','ok'])::ENUM('sad','ok','happy') e) ORDER BY e

query enum_aggs
SELECT max(e) AS hi, min(e) AS lo, list(e) AS l, typeof(max(e)) AS t, string_agg(e, ',') AS s, count(DISTINCT e) AS n FROM (SELECT unnest(['happy','sad','ok','sad'])::ENUM('sad','ok','happy') e)

query enum_group ordered
SELECT e, count(*) AS n FROM (SELECT unnest(['happy','sad','ok','sad'])::ENUM('sad','ok','happy') e) GROUP BY e ORDER BY e DESC

query enum_window ordered
SELECT row_number() OVER (ORDER BY e) AS r, e FROM (SELECT unnest(['ok','sad'])::ENUM('sad','ok') e) ORDER BY r

query enum_arg_first
SELECT arg_max(e, e) AS a, first(e ORDER BY e) AS f, any_value(e) IS NOT NULL AS v FROM (SELECT unnest(['ok','sad'])::ENUM('sad','ok') e)

query enum_functions
SELECT enum_range(NULL::ENUM('a','b')) AS r, enum_first(NULL::ENUM('a','b')) AS f, enum_last('a'::ENUM('a','b')) AS l, enum_code('b'::ENUM('a','b')) AS c, typeof(enum_code('b'::ENUM('a','b'))) AS t

query enum_nested
SELECT [('b'::ENUM('a','b'))] AS l, {'x': 'a'::ENUM('a','b')} AS s, to_json('a'::ENUM('a','b')) AS j, typeof([('b'::ENUM('a','b'))]) AS t

query enum_cross_compare
SELECT 'a'::ENUM('a','b') = 'a'::ENUM('a','c') AS eq, 'a'::ENUM('a','b') < 'b'::ENUM('b','a') AS lt, 'a'::ENUM('a','b') = 'c' AS miss

query enum_unify
SELECT typeof(CASE WHEN true THEN 'a'::ENUM('a','b') ELSE 'zz' END) AS t1, typeof(CASE WHEN true THEN 'a'::ENUM('a','b') ELSE 'b'::ENUM('a','b') END) AS t2, typeof(coalesce(NULL, 'a'::ENUM('a','b'))) AS t3, typeof(coalesce('a'::ENUM('a','b'), 'q')) AS t4, [e, 'zz'] AS l FROM (SELECT 'ok'::ENUM('sad','ok') e)

query enum_like_in
SELECT e LIKE 's%' AS a, e IN ('ok', 'x') AS b, e::VARCHAR < 'p' AS c FROM (SELECT 'sad'::ENUM('sad','ok') e)

query enum_hash
SELECT hash('b'::ENUM('a','b')) AS h, hash('a'::ENUM('a','b')) AS h0

query enum_try_cast
SELECT TRY_CAST('bad' AS ENUM('a','b')) AS a, TRY_CAST('b' AS ENUM('a','b')) AS b

query enum_join
SELECT l.e, r.n FROM (SELECT unnest(['x','y'])::ENUM('x','y') e) l JOIN (SELECT 'y'::ENUM('x','y') e, 2 n) r ON l.e = r.e

query enum_pq_source
SELECT * FROM (VALUES (1, 'ok'::ENUM('sad','ok')), (2, NULL), (3, 'sad'::ENUM('sad','ok'))) v(id, e)

query enum_parquet_upstream
SELECT id, e, typeof(e) AS t FROM enum_pq_source

query enum_bad error
SELECT 'bad'::ENUM('a','b')

query enum_no_int_cast error
SELECT ('a'::ENUM('a','b'))::INT
