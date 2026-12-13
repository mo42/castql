-- A DuckDB database file for the corpus (seeds/files/shop.duckdb, made by run.py).
CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy');
CREATE TABLE items(id INTEGER PRIMARY KEY, name VARCHAR, price DECIMAL(10,2), qty SMALLINT, big BIGINT,
  huge HUGEINT, ub UBIGINT, f DOUBLE, ok BOOLEAN, added DATE, seen TIMESTAMP, seen_tz TIMESTAMPTZ,
  t TIME, dur INTERVAL, raw BLOB, j JSON, tags VARCHAR[], pt STRUCT(x INTEGER, y VARCHAR),
  m MAP(VARCHAR, INTEGER), mood mood);
INSERT INTO items VALUES
 (1, 'apple', 1.25, 10, 9000000000, 12345678901234567890123456789, 18446744073709551615, 2.25,
  true, '2024-01-05', '2024-01-05 10:00:00', '2024-01-05 10:00:00+00', '10:30:00', INTERVAL '1 day 2 hours',
  '\x01\x02'::BLOB, '{"a": 1}', ['x', 'y'], {'x': 1, 'y': 'one'}, MAP {'k': 1}, 'happy'),
 (2, 'pear', NULL, 3, -1, -5, 0, -0.5, false, '1999-12-31', NULL, '2024-06-01 12:00:00+02', NULL,
  INTERVAL '-3 months', NULL, 'null', [], NULL, MAP {}, 'sad'),
 (3, '', 0.10, NULL, NULL, NULL, NULL, 1e300, NULL, NULL, '2024-03-01 00:00:01.5', NULL, '23:59:59.999999',
  INTERVAL '1 year 2 months 3 days 04:05:06.789', 'hi\x5C'::BLOB, NULL, NULL, {'x': NULL, 'y': NULL}, NULL, NULL);
CREATE TABLE orders(oid INTEGER, item_id INTEGER, n INTEGER);
INSERT INTO orders VALUES (1, 1, 2), (2, 1, 5), (3, 2, 1), (4, 4, 9);
CREATE VIEW cheap AS SELECT id, name FROM items WHERE price < 2;
CREATE SCHEMA sales;
CREATE TABLE sales."Odd Name"("Mixed Case" VARCHAR, x INTEGER);
INSERT INTO sales."Odd Name" VALUES ('a', 1), ('b', 2);
CREATE TABLE big AS SELECT range AS id, range % 7 AS k, range * 0.5 AS v FROM range(1, 300001);
