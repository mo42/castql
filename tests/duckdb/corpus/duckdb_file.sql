query ddb_all_types ordered
ATTACH 'seeds/files/shop.duckdb' AS dd (READ_ONLY);
SELECT * FROM dd.items ORDER BY id

query ddb_typeof
ATTACH 'seeds/files/shop.duckdb' AS dd (READ_ONLY);
SELECT typeof(price) AS a, typeof(huge) AS b, typeof(ub) AS c, typeof(seen_tz) AS d, typeof(dur) AS e,
  typeof(raw) AS f, typeof(j) AS g, typeof(tags) AS h, typeof(pt) AS i, typeof(m) AS k, typeof(mood) AS l
FROM dd.items LIMIT 1

query ddb_enum_order ordered
ATTACH 'seeds/files/shop.duckdb' AS dd (READ_ONLY);
SELECT id, mood FROM dd.items ORDER BY mood NULLS LAST, id

query ddb_main_schema
ATTACH 'seeds/files/shop.duckdb' AS dd (READ_ONLY);
SELECT count(*) AS n FROM dd.main.orders

query ddb_join_group ordered
ATTACH 'seeds/files/shop.duckdb' AS dd (READ_ONLY);
SELECT i.name, sum(o.n) AS n FROM dd.items i JOIN dd.orders o ON o.item_id = i.id GROUP BY i.name ORDER BY n DESC

query ddb_view
ATTACH 'seeds/files/shop.duckdb' AS dd (READ_ONLY);
SELECT * FROM dd.cheap

query ddb_schema_qualified
ATTACH 'seeds/files/shop.duckdb' AS dd (READ_ONLY);
SELECT "Mixed Case", x FROM dd.sales."Odd Name"

query ddb_count_only
ATTACH 'seeds/files/shop.duckdb' AS dd (READ_ONLY);
SELECT count(*) AS n FROM dd.big

query ddb_big_agg
ATTACH 'seeds/files/shop.duckdb' AS dd (READ_ONLY);
SELECT k, count(*) AS n, sum(v) AS s FROM dd.big GROUP BY k

query ddb_nested_access
ATTACH 'seeds/files/shop.duckdb' AS dd (READ_ONLY);
SELECT id, pt.x AS x, tags[1] AS t1, m['k'] AS mk, len(tags) AS n FROM dd.items

query ddb_with_sqlite
ATTACH 'seeds/files/shop.duckdb' AS dd (READ_ONLY);
ATTACH 'seeds/files/shop.db' AS lite (TYPE sqlite);
SELECT count(*) AS n FROM dd.orders o JOIN lite.items i ON i.id = o.item_id

query ddb_sqlite_untyped
ATTACH 'seeds/files/shop.db' AS lite2;
SELECT count(*) AS n FROM lite2.items

query ddb_missing_table error
ATTACH 'seeds/files/shop.duckdb' AS dd (READ_ONLY);
SELECT * FROM dd.nope

query ddb_missing_file error
ATTACH 'seeds/files/nope.duckdb' AS dd (READ_ONLY);
SELECT * FROM dd.items
