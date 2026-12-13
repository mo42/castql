-- MySQL/MariaDB data for the corpus's $MY queries (loaded by run.py).
CREATE TABLE items(id int PRIMARY KEY, name varchar(20), price decimal(10,2), qty smallint,
  big bigint, ubig bigint unsigned, tiny tinyint, f4 float, f8 double, ok boolean, added date,
  seen datetime(6), ts timestamp(6) NULL, t time(6), yr year, code char(3), txt text,
  raw varbinary(10), bl blob, mood enum('sad','ok','happy'), tags set('a','b','c'), j json,
  bits bit(8), med mediumint, umed int unsigned);
INSERT INTO items VALUES
 (1, 'apple', 1.25, 10, 9000000000, 18446744073709551615, -5, 1.5, 2.25, true, '2024-01-05',
  '2024-01-05 10:00:00.5', '2024-01-05 10:00:00', '10:30:00', 2024, 'ab', 'long text',
  x'0102', x'00ff', 'happy', 'a,c', '{"a": 1}', b'00000101', -100, 4000000000),
 (2, 'pear', NULL, 3, -1, 0, 127, NULL, -0.5, false, '1999-12-31', NULL, NULL, '-01:00:00', NULL,
  'c', '', NULL, NULL, 'sad', '', 'null', NULL, NULL, NULL),
 (3, '', 0.10, NULL, NULL, NULL, NULL, 0, 1e300, NULL, NULL, '2024-03-01 00:00:01.5', NULL,
  '838:59:59', 1999, NULL, NULL, x'', x'61', NULL, 'b', NULL, b'11111111', 8388607, 0);
CREATE TABLE orders(oid int AUTO_INCREMENT PRIMARY KEY, item_id int, n int);
INSERT INTO orders(item_id, n) VALUES (1, 2), (1, 5), (2, 1), (4, 9);
CREATE TABLE texts(id int, s text);
INSERT INTO texts VALUES (1, 'tab\there'), (2, 'line\nbreak'), (3, 'back\\slash'), (4, 'Grüße ✓'),
  (5, 'quote"s and ''single'''), (6, NULL), (7, '');
CREATE TABLE `Odd Name`(`Mixed Case` varchar(5), x int);
INSERT INTO `Odd Name` VALUES ('a', 1), ('b', 2);
CREATE VIEW cheap AS SELECT id, name FROM items WHERE price < 2;
CREATE TABLE big(id int, k int, v double);
INSERT INTO big SELECT seq, seq % 7, seq * 0.5 FROM seq_1_to_200000;
CREATE TABLE probe(a tinyint unsigned, b smallint unsigned, c mediumint unsigned, d decimal(65,2),
  e decimal(38,0), f tinyint(1), g bit(1), h bit(16), k binary(3), l longtext, m double unsigned,
  o numeric, r date);
INSERT INTO probe VALUES (200, 60000, 16000000, 123.45, 5, 1, b'1', b'0000000100000001', 'ab', 'l',
  2.5, 7, '0000-00-00');
CREATE TABLE tt(t time(6), t0 time, d date, dt datetime, ts timestamp NULL);
INSERT INTO tt VALUES ('10:30:00.5', '-838:59:59', '0000-00-00', '0000-00-00 00:00:00', '2024-07-01 12:00:00');
