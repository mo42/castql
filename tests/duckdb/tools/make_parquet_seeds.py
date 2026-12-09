#!/usr/bin/env python3
"""Writes the Parquet seeds of the conformance tests with DuckDB: the same
table of every supported type in each compression codec, and with Parquet
format v2 (data page v2; DELTA_BINARY_PACKED, DELTA_(LENGTH_)BYTE_ARRAY and
BYTE_STREAM_SPLIT encodings). Small row groups give several per file.

    pip install duckdb
    python3 tests/duckdb/tools/make_parquet_seeds.py
"""
import os

import duckdb

SEEDS = os.path.join(os.path.dirname(__file__), "..", "seeds")

TABLE = """
SELECT
    i AS id,
    (i % 7 - 3)::TINYINT AS i8,
    (i * 200 - 30000)::SMALLINT AS i16,
    CASE WHEN i % 5 = 0 THEN NULL ELSE (i * 7919 - 1000000)::INTEGER END AS i32,
    (i::BIGINT * 1000000007 - 100000000000) AS i64,
    (i % 250)::UTINYINT AS u8,
    (i * 200)::USMALLINT AS u16,
    (i::UBIGINT * 14000000)::UINTEGER AS u32,
    (i::UBIGINT * 60000000000000000)::UBIGINT AS u64,
    (i / 8.0)::FLOAT AS f32,
    CASE WHEN i % 6 = 0 THEN NULL ELSE i * 1.25 - 100 END AS f64,
    (i / 10.0 - 5)::DECIMAL(4, 1) AS dec4,
    (i * 1234.567 - 99999)::DECIMAL(15, 3) AS dec15,
    (i::DECIMAL(30, 5) * 123456789012.34567::DECIMAL(30, 5) - 1000000000000000)::DECIMAL(30, 5) AS dec30,
    'grp_' || (i % 4) AS s_dict,
    CASE WHEN i % 9 = 0 THEN NULL ELSE repeat(chr((97 + i % 26)::INTEGER), (i % 5)::INTEGER) || ' é ' || i END AS s,
    i % 3 = 0 AS b,
    CASE WHEN i % 4 = 0 THEN NULL ELSE i % 2 = 0 END AS b_null,
    DATE '2020-01-01' + (i * 13 - 2000)::INTEGER AS d,
    TIMESTAMP '2021-06-01 12:00:00' + to_microseconds(i * 3600000123) AS ts,
    TIME '00:00:00' + to_microseconds(i * 251000001 % 86400000000) AS t,
    to_months(i % 13) + to_days(i % 40) + to_milliseconds(i * 1001) AS iv,
    ('00000000-0000-4000-8000-' || lpad(i::VARCHAR, 12, '0'))::UUID AS uid
FROM (SELECT range AS i FROM range(1, 301))
"""

FILES = {
    "pq_snappy": "COMPRESSION snappy",
    "pq_zstd": "COMPRESSION zstd",
    "pq_gzip": "COMPRESSION gzip",
    "pq_lz4": "COMPRESSION lz4",
    "pq_brotli": "COMPRESSION brotli",
    "pq_plain": "COMPRESSION uncompressed",
    "pq_v2": "COMPRESSION zstd, PARQUET_VERSION v2",
}

db = duckdb.connect()
for name, opts in FILES.items():
    path = os.path.join(SEEDS, name + ".parquet")
    db.execute(f"COPY ({TABLE}) TO '{path}' (FORMAT parquet, ROW_GROUP_SIZE 100, {opts})")
    encs = db.execute(
        f"SELECT list(DISTINCT encodings ORDER BY encodings), list(DISTINCT compression) FROM parquet_metadata('{path}')"
    ).fetchone()
    print(f"{name}: {os.path.getsize(path)} bytes, {encs}")
