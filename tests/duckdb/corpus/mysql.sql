query my_all_types ordered
ATTACH '$MY' AS my (TYPE mysql, READ_ONLY);
SELECT id, name, price, qty, big, ubig, tiny, f4, f8, ok, added, seen, ts, t, yr, code, txt, raw, bl, mood, tags, bits, med, umed FROM my.items ORDER BY id

query my_typeof
ATTACH '$MY' AS my (TYPE mysql, READ_ONLY);
SELECT typeof(id) AS a, typeof(price) AS b, typeof(qty) AS c, typeof(big) AS d, typeof(ubig) AS e, typeof(tiny) AS f,
  typeof(f8) AS g, typeof(ok) AS h, typeof(added) AS i, typeof(seen) AS j, typeof(ts) AS k, typeof(t) AS l, typeof(yr) AS m,
  typeof(txt) AS n, typeof(raw) AS o, typeof(mood) AS p, typeof(bits) AS q, typeof(med) AS r, typeof(umed) AS s, typeof(j) AS u
FROM my.items LIMIT 1

query my_probe_types
ATTACH '$MY' AS my (TYPE mysql, READ_ONLY);
SELECT a, b, c, d, e, f, g, h, k, l, m, o, r, typeof(a) AS ta, typeof(c) AS tc, typeof(d) AS td, typeof(e) AS te, typeof(g) AS tg, typeof(h) AS th FROM my.probe

query my_db_qualified
ATTACH '$MY' AS my (TYPE mysql, READ_ONLY);
SELECT * FROM my.shop.orders

query my_join_group ordered
ATTACH '$MY' AS my (TYPE mysql, READ_ONLY);
SELECT i.name, sum(o.n) AS n FROM my.items i JOIN my.orders o ON o.item_id = i.id GROUP BY i.name ORDER BY n DESC

query my_left_join_seed
ATTACH '$MY' AS my (TYPE mysql, READ_ONLY);
SELECT o.oid, i.name FROM my.orders o LEFT JOIN my.items i ON i.id = o.item_id

query my_view
ATTACH '$MY' AS my (TYPE mysql, READ_ONLY);
SELECT * FROM my.cheap

query my_odd_name
ATTACH '$MY' AS my (TYPE mysql, READ_ONLY);
SELECT "Mixed Case", x FROM my."Odd Name"

query my_count_only
ATTACH '$MY' AS my (TYPE mysql, READ_ONLY);
SELECT count(*) AS n FROM my.big

query my_big_agg
ATTACH '$MY' AS my (TYPE mysql, READ_ONLY);
SELECT k, count(*) AS n, sum(v) AS s FROM my.big GROUP BY k

query my_text_escapes
ATTACH '$MY' AS my (TYPE mysql, READ_ONLY);
SELECT id, s, length(s) AS n FROM my.texts

query my_json_text
ATTACH '$MY' AS my (TYPE mysql, READ_ONLY);
SELECT id, j::VARCHAR AS j, json_extract(j, '$.a') AS a FROM my.items

query my_zero_dates
ATTACH '$MY' AS my (TYPE mysql, READ_ONLY);
SELECT t, t0, d, dt, d IS NULL AS dnull FROM my.tt

query my_blob_funcs ordered
ATTACH '$MY' AS my (TYPE mysql, READ_ONLY);
SELECT id, octet_length(bl) AS n, hex(raw) AS h FROM my.items ORDER BY id

query my_query
ATTACH '$MY' AS my (TYPE mysql, READ_ONLY);
SELECT * FROM mysql_query('my', 'SELECT id, name, price * 2 AS p FROM items')

query my_query_outer
ATTACH '$MY' AS my (TYPE mysql, READ_ONLY);
SELECT q.p, o.n FROM mysql_query('my', 'SELECT id, price * 2 AS p FROM items WHERE price IS NOT NULL') q JOIN my.orders o ON o.item_id = q.id

query my_prefix_attach
ATTACH 'mysql:$MY' AS my2;
SELECT count(*) AS n FROM my2.orders

query my_with_pg_style_filters
ATTACH '$MY' AS my (TYPE mysql, READ_ONLY);
SELECT name FROM my.items WHERE ok AND added >= DATE '2024-01-01'

query my_missing_table error
ATTACH '$MY' AS my (TYPE mysql, READ_ONLY);
SELECT * FROM my.nope

query my_bad_query error
ATTACH '$MY' AS my (TYPE mysql, READ_ONLY);
SELECT * FROM mysql_query('my', 'SELECT nope FROM items')

query my_query_unattached error
SELECT * FROM mysql_query('zz', 'SELECT 1')
