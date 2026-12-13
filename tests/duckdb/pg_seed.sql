-- PostgreSQL data for the corpus's $PG queries (loaded by run.py).
CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy');
CREATE TABLE items(id int PRIMARY KEY, name text, price numeric(10,2), qty smallint, big bigint,
  f4 real, f8 double precision, ok boolean, added date, seen timestamp, seen_tz timestamptz,
  t time, dur interval, code varchar(5), ch char(3), raw bytea, u uuid, j json, jb jsonb,
  tags text[], nums int[], m mood, n numeric);
INSERT INTO items VALUES
 (1, 'apple', 1.25, 10, 9000000000, 1.5, 2.25, true, '2024-01-05', '2024-01-05 10:00:00',
  '2024-01-05 10:00:00+00', '10:30:00', '1 day 2 hours', 'A1', 'ab', '\x0102',
  'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', '{"a": 1}', '{"b": [1, 2]}', '{x,y}', '{1,NULL,3}',
  'happy', 3.14159),
 (2, 'pear', NULL, 3, -1, NULL, -0.5, false, '1999-12-31', NULL, '2024-06-01 12:00:00+02', NULL,
  '-3 months', 'B2', 'c', NULL, NULL, 'null', '[]', '{}', NULL, 'sad', NULL),
 (3, '', 0.10, NULL, NULL, 0, 1e300, NULL, NULL, '2024-03-01 00:00:01.5', NULL, '23:59:59.999999',
  '1 year 2 mons 3 days 04:05:06.789', NULL, NULL, 'hi\\'::bytea, NULL, NULL, NULL, NULL, '{}', NULL,
  12345678901234567890.123);
CREATE TABLE orders(oid serial, item_id int, n int);
INSERT INTO orders(item_id, n) VALUES (1, 2), (1, 5), (2, 1), (4, 9);
CREATE TABLE texts(id int, s text);
INSERT INTO texts VALUES (1, E'tab\there'), (2, E'line\nbreak'), (3, E'back\\slash'), (4, 'Grüße ✓'),
  (5, E'quote"s and ''single'''), (6, NULL), (7, '');
CREATE TABLE big AS SELECT g AS id, g % 7 AS k, (g * 0.5)::float8 AS v FROM generate_series(1, 200000) g;
CREATE SCHEMA sales;
CREATE TABLE sales."Odd Name"("Mixed Case" text, x int);
INSERT INTO sales."Odd Name" VALUES ('a', 1), ('b', 2);
CREATE VIEW cheap AS SELECT id, name FROM items WHERE price < 2;
CREATE TABLE times(id int, tt timetz, t time);
INSERT INTO times VALUES (1, '10:30:00+02', '10:30:00'), (2, '23:59:59.5-05:30', '00:00:01'), (3, NULL, NULL);
