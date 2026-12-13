query pg_all_types ordered
ATTACH '$PG' AS pg (TYPE postgres, READ_ONLY);
SELECT * FROM pg.items ORDER BY id

query pg_typeof
ATTACH '$PG' AS pg (TYPE postgres, READ_ONLY);
SELECT typeof(id) AS a, typeof(price) AS b, typeof(qty) AS c, typeof(big) AS d, typeof(f8) AS e,
  typeof(ok) AS f, typeof(added) AS g, typeof(seen) AS h, typeof(seen_tz) AS i, typeof(t) AS j,
  typeof(dur) AS k, typeof(code) AS l, typeof(tags) AS m, typeof(nums) AS n, typeof(n) AS o
FROM pg.items LIMIT 1

query pg_schema_qualified
ATTACH '$PG' AS pg (TYPE postgres, READ_ONLY);
SELECT "Mixed Case", x * 10 AS x10 FROM pg.sales."Odd Name"

query pg_public_qualified
ATTACH '$PG' AS pg (TYPE postgres, READ_ONLY);
SELECT count(*) AS n, sum(n) AS total FROM pg.public.orders

query pg_join_group ordered
ATTACH '$PG' AS pg (TYPE postgres, READ_ONLY);
SELECT i.name, sum(o.n) AS n, count(*) AS orders
FROM pg.items i JOIN pg.orders o ON o.item_id = i.id
GROUP BY ALL ORDER BY 1

query pg_left_join_seed
ATTACH '$PG' AS pg (TYPE postgres, READ_ONLY);
SELECT o.oid, i.name FROM pg.orders o LEFT JOIN pg.items i ON i.id = o.item_id

query pg_view
ATTACH '$PG' AS pg (TYPE postgres, READ_ONLY);
SELECT * FROM pg.cheap

query pg_count_only
ATTACH '$PG' AS pg (TYPE postgres, READ_ONLY);
SELECT count(*) AS n FROM pg.items

query pg_filters
ATTACH '$PG' AS pg (TYPE postgres, READ_ONLY);
SELECT id FROM pg.items
WHERE seen_tz >= TIMESTAMPTZ '2024-01-05 11:00:00+01' AND added < DATE '2024-02-01' AND ok

query pg_nulls
ATTACH '$PG' AS pg (TYPE postgres, READ_ONLY);
SELECT id, price IS NULL AS no_price, coalesce(qty, -1) AS qty, dur IS NULL AS no_dur FROM pg.items

query pg_time_math
ATTACH '$PG' AS pg (TYPE postgres, READ_ONLY);
SELECT id, seen + dur AS later, date_part('hour', seen_tz) AS h, t + INTERVAL 1 MINUTE AS t1,
  epoch_us(seen) AS us
FROM pg.items

query pg_arrays
ATTACH '$PG' AS pg (TYPE postgres, READ_ONLY);
SELECT id, len(tags) AS nt, list_sum(nums) AS s, nums[1] AS first, list_contains(tags, 'y') AS has_y
FROM pg.items

query pg_unnest
ATTACH '$PG' AS pg (TYPE postgres, READ_ONLY);
SELECT id, unnest(tags) AS tag FROM pg.items

query pg_text_escapes
ATTACH '$PG' AS pg (TYPE postgres, READ_ONLY);
SELECT id, s, length(s) AS n FROM pg.texts

query pg_json_text
ATTACH '$PG' AS pg (TYPE postgres, READ_ONLY);
SELECT id, j::JSON->>'a' AS a, json_array_length(jb::JSON, '$.b') AS nb FROM pg.items

query pg_big_agg
ATTACH '$PG' AS pg (TYPE postgres, READ_ONLY);
SELECT k, count(*) AS n, sum(v) AS s, min(id) AS lo, max(id) AS hi FROM pg.big GROUP BY k

query pg_window ordered
ATTACH '$PG' AS pg (TYPE postgres, READ_ONLY);
SELECT id, k, row_number() OVER (PARTITION BY k ORDER BY id DESC) AS r
FROM pg.big WHERE id <= 20 ORDER BY id

query pg_subquery
ATTACH '$PG' AS pg (TYPE postgres, READ_ONLY);
SELECT name FROM pg.items WHERE id IN (SELECT item_id FROM pg.orders WHERE n > 1)

query pg_with_local
ATTACH '$PG' AS pg (TYPE postgres, READ_ONLY);
SELECT o.oid, o.n * u.x AS m
FROM pg.orders o JOIN (VALUES (1, 10), (2, 20)) u(id, x) ON u.id = o.item_id

query pg_query
ATTACH '$PG' AS pg (TYPE postgres, READ_ONLY);
SELECT * FROM postgres_query('pg', 'SELECT id, price * 2 AS p, tags, upper(name) AS u FROM items')

query pg_query_outer
ATTACH '$PG' AS pg (TYPE postgres, READ_ONLY);
SELECT k, count(*) AS n
FROM postgres_query('pg', 'SELECT id % 3 AS k FROM big WHERE id < 100') GROUP BY k

query pg_prefix_attach
ATTACH 'postgres:$PG' AS pg2;
SELECT count(*) AS n FROM pg2.orders

query pg_missing_table error
ATTACH '$PG' AS pg (TYPE postgres, READ_ONLY);
SELECT * FROM pg.nope

query pg_unknown_db error
ATTACH '$PG' AS pg (TYPE postgres, READ_ONLY);
SELECT * FROM nodb.items

query pg_bad_query error
ATTACH '$PG' AS pg (TYPE postgres, READ_ONLY);
SELECT * FROM postgres_query('pg', 'SELECT nope FROM items')

query pg_query_unattached error
SELECT * FROM postgres_query('zz', 'SELECT 1')

query attach_sqlite
ATTACH 'seeds/files/shop.db' AS lite (TYPE sqlite);
SELECT id, name, price, added FROM lite.items

query attach_sqlite_join
ATTACH 'seeds/files/shop.db' AS lite (TYPE sqlite);
SELECT i.name, count(*) AS n FROM lite.items i JOIN lite.orders o ON o.item_id = i.id GROUP BY ALL

query attach_sqlite_main
ATTACH 'seeds/files/shop.db' AS lite (TYPE sqlite);
SELECT count(*) AS n FROM lite.main."odd name"

query pg_timetz
ATTACH '$PG' AS pg (TYPE postgres, READ_ONLY);
SELECT id, tt, t, typeof(tt) AS ty, extract(timezone FROM tt) AS off FROM pg.times

query pg_bytea ordered
ATTACH '$PG' AS pg (TYPE postgres, READ_ONLY);
SELECT id, raw, typeof(raw) AS t, octet_length(raw) AS n, hex(raw) AS h FROM pg.items ORDER BY id

query attach_sqlite_blob ordered
ATTACH 'seeds/files/blobs.db' AS lb (TYPE sqlite);
SELECT id, data, typeof(data) AS t, octet_length(data) AS n FROM lb.b ORDER BY id

query pg_enum ordered
ATTACH '$PG' AS pg (TYPE postgres, READ_ONLY);
SELECT id, m, typeof(m) AS t, m < 'ok' AS lt_text FROM pg.items ORDER BY m, id

query pg_enum_group ordered
ATTACH '$PG' AS pg (TYPE postgres, READ_ONLY);
SELECT m, count(*) AS n, max(m) AS hi FROM pg.items GROUP BY m ORDER BY m DESC
