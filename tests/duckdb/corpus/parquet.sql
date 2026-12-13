# Parquet sources: seeds written by DuckDB (tools/make_parquet_seeds.py) in
# every codec and in format v2, read by name, by path and with
# read_parquet(); and models read by other models, which castql materializes
# as Parquet.

query pq_all_snappy
SELECT * FROM pq_snappy ORDER BY id

query pq_all_zstd
SELECT * FROM pq_zstd ORDER BY id

query pq_all_gzip
SELECT * FROM pq_gzip ORDER BY id

query pq_all_lz4
SELECT * FROM pq_lz4 ORDER BY id

query pq_all_brotli
SELECT * FROM pq_brotli ORDER BY id

query pq_all_plain
SELECT * FROM pq_plain ORDER BY id

query pq_all_v2
SELECT * FROM pq_v2 ORDER BY id

query pq_by_path
SELECT id, s, d FROM 'seeds/pq_snappy.parquet' WHERE id % 50 = 0 ORDER BY id

query pq_read_parquet
SELECT count(*) AS n, sum(i64) AS s, min(ts) AS lo, max(ts) AS hi FROM read_parquet('seeds/pq_zstd.parquet')

query pq_parquet_scan
SELECT count(*) AS n FROM parquet_scan('seeds/pq_v2.parquet') WHERE b

query pq_aggregate
SELECT s_dict, count(*) AS n, count(i32) AS n32, sum(dec15) AS total, avg(f64) AS mean, max(s) AS top, bool_or(b_null) AS any_b
FROM pq_v2 GROUP BY s_dict ORDER BY s_dict

query pq_filter_nulls
SELECT id FROM pq_gzip WHERE i32 IS NULL OR f64 IS NULL OR s IS NULL ORDER BY id

query pq_unsigned
SELECT max(u8) AS a, max(u16) AS b, max(u32) AS c, max(u64) AS d, sum(u32) AS e FROM pq_lz4

query pq_decimals
SELECT sum(dec4) AS a, min(dec15) AS b, max(dec30) AS c, sum(dec30) AS d FROM pq_brotli

query pq_temporal
SELECT id, d + 1 AS d1, date_part('hour', ts) AS h, t, iv, ts + iv AS later FROM pq_plain WHERE id <= 12 ORDER BY id

query pq_join_csv
SELECT t.id, t.grp, p.s_dict, p.u32 FROM t JOIN pq_snappy p ON p.id = t.id ORDER BY t.id

query pq_codecs_agree
SELECT count(*) AS n FROM pq_snappy a JOIN pq_v2 b USING (id)
WHERE a.s IS NOT DISTINCT FROM b.s AND a.f64 IS NOT DISTINCT FROM b.f64 AND a.dec30 = b.dec30 AND a.iv = b.iv AND a.uid = b.uid

query pq_window
SELECT id, sum(i16) OVER (PARTITION BY s_dict ORDER BY id ROWS 2 PRECEDING) AS w FROM pq_zstd WHERE id <= 20 ORDER BY id

query pq_missing error
SELECT * FROM 'seeds/nope.parquet'

query pq_remote error
SELECT * FROM 'https://example.com/data.parquet'

# A model read by other models: written as Parquet, read back with every
# type intact (including values a CSV round trip would lose).
query pq_mid_types
SELECT id, i8, i16, i32, i64, u8, u16, u32, u64, f32, f64, dec4, dec15, dec30, s, b, b_null, d, ts, t, uid,
    id::HUGEINT * 100000000000000000000 AS huge,
    CASE WHEN id % 3 = 0 THEN NULL ELSE to_days(id) + to_microseconds(id * 1234567) END AS iv_us,
    CASE WHEN id % 4 = 0 THEN NULL ELSE 'line1' || chr(10) || 'line2, "quoted"' END AS awkward,
    NULL AS nothing
FROM pq_snappy

query pq_mid_use
SELECT * FROM pq_mid_types ORDER BY id

query pq_mid_agg
SELECT b, count(*) AS n, sum(huge) AS huge, sum(dec30) AS d30, max(iv_us) AS iv, count(nothing) AS z FROM pq_mid_types GROUP BY b ORDER BY b

query pq_mid_empty
SELECT id, s FROM pq_mid_types WHERE id < 0

query pq_mid_empty_use
SELECT count(*) AS n, max(s) AS s FROM pq_mid_empty
