query dml_ctas ordered
CREATE TABLE d_ctas AS SELECT id, grp, x * 2 AS x2, s FROM t WHERE id <= 4;
SELECT * FROM d_ctas ORDER BY id

query dml_insert_values ordered
CREATE TABLE d_vals (a INTEGER, b VARCHAR);
INSERT INTO d_vals VALUES (1, 'x'), (2, NULL);
INSERT INTO d_vals SELECT a + 10, b || '!' FROM d_vals;
INSERT INTO d_vals VALUES (3, 'three');
SELECT * FROM d_vals

query dml_insert_columns ordered
CREATE TABLE d_cols (a INTEGER, b VARCHAR DEFAULT 'dflt', c DOUBLE);
INSERT INTO d_cols (c, a) VALUES (1.5, 1);
INSERT INTO d_cols (b) VALUES ('only b');
INSERT INTO d_cols BY NAME SELECT 2.5 AS c, 'named' AS b;
INSERT INTO d_cols DEFAULT VALUES;
SELECT * FROM d_cols

query dml_insert_cast ordered
CREATE TABLE d_cast (i INTEGER, v VARCHAR, d DECIMAL(10,2), dt DATE, ts TIMESTAMP);
INSERT INTO d_cast VALUES ('42', 7, 3.14159, '2024-02-29', '2024-01-02 03:04:05');
INSERT INTO d_cast SELECT 1.6, true, 2, DATE '2024-03-01', DATE '2024-03-02';
SELECT * FROM d_cast

query dml_update ordered
CREATE TABLE d_upd AS SELECT id, grp, x, s FROM t;
UPDATE d_upd SET x = x * 10, s = upper(s) WHERE grp = 'a';
UPDATE d_upd SET grp = s, s = grp WHERE id = 3;
SELECT * FROM d_upd

query dml_update_null_where ordered
CREATE TABLE d_updn AS SELECT * FROM (VALUES (1, NULL), (2, 5), (3, 1)) v(a, b);
UPDATE d_updn SET a = -a WHERE b > 2;
UPDATE d_updn SET b = 0 WHERE b IS NULL;
SELECT * FROM d_updn

query dml_update_from ordered
CREATE TABLE d_updf AS SELECT id, grp FROM t;
UPDATE d_updf SET grp = u.label FROM u WHERE u.id = d_updf.id;
SELECT * FROM d_updf

query dml_update_alias ordered
CREATE TABLE d_upda AS SELECT id, x FROM t;
UPDATE d_upda AS q SET x = (SELECT max(w) FROM u) WHERE q.id IN (SELECT id FROM u WHERE label = 'two');
SELECT * FROM d_upda

query dml_delete ordered
CREATE TABLE d_del AS SELECT id, grp, x FROM t;
DELETE FROM d_del WHERE x > 30 OR x IS NULL;
DELETE FROM d_del AS q USING u WHERE u.id = q.id AND u.label = 'one';
SELECT * FROM d_del

query dml_truncate_drop ordered
CREATE TABLE d_tr AS SELECT 1 AS a;
TRUNCATE d_tr;
INSERT INTO d_tr VALUES (2);
DROP TABLE d_tr;
DROP TABLE IF EXISTS d_tr;
CREATE TABLE d_tr AS SELECT 'again' AS a;
CREATE TABLE IF NOT EXISTS d_tr AS SELECT 'ignored' AS a;
SELECT * FROM d_tr

query dml_self_insert ordered
CREATE TABLE d_self AS SELECT range AS n FROM range(3);
INSERT INTO d_self SELECT * FROM d_self;
INSERT INTO d_self SELECT n + 100 FROM d_self WHERE n > 0;
SELECT * FROM d_self

query dml_csv_file ordered
CREATE TABLE 'd_file.csv' AS SELECT id, s FROM t WHERE id < 3;
INSERT INTO 'd_file.csv' VALUES (9, 'nine');
UPDATE 'd_file.csv' SET s = 'changed' WHERE id = 1;
SELECT * FROM 'd_file.csv'

query dml_parquet_file ordered
CREATE TABLE 'd_file.parquet' (k VARCHAR, v BIGINT);
INSERT INTO 'd_file.parquet' VALUES ('a', 1), ('b', 2);
DELETE FROM 'd_file.parquet' WHERE k = 'a';
SELECT * FROM 'd_file.parquet'

query dml_types ordered
CREATE TABLE d_types AS SELECT 1::TINYINT AS ti, 123456789012::BIGINT AS bi, 1.5::DOUBLE AS f, 12.345::DECIMAL(10,3) AS dec, 'x' AS v, true AS bo, DATE '2024-01-02' AS d, TIMESTAMP '2024-01-02 03:04:05.678' AS ts, INTERVAL 3 DAY AS iv, [1, 2, NULL] AS l, {'a': 1, 'b': 'z'} AS st, MAP {'k': 1} AS m, '\xAB'::BLOB AS bl;
INSERT INTO d_types SELECT ti + 1, bi + 1, f * 2, dec * 2, v || 'y', NOT bo, d + 1, ts + INTERVAL 1 HOUR, iv * 2, l || [3], {'a': 2, 'b': 'w'}, MAP {'j': 2}, bl || '\xCD'::BLOB FROM d_types;
SELECT * FROM d_types

query dml_not_null ordered
CREATE TABLE d_nn (a INTEGER NOT NULL, b VARCHAR);
INSERT INTO d_nn VALUES (1, 'x'), (2, NULL);
UPDATE d_nn SET b = 'y' WHERE a = 2;
SELECT * FROM d_nn

query dml_not_null_insert error
CREATE TABLE d_nn2 (a INTEGER NOT NULL, b VARCHAR);
INSERT INTO d_nn2 VALUES (NULL, 'x');
SELECT * FROM d_nn2

query dml_not_null_omitted error
CREATE TABLE d_nn3 (a INTEGER NOT NULL, b VARCHAR);
INSERT INTO d_nn3 (b) VALUES ('x');
SELECT * FROM d_nn3

query dml_not_null_update error
CREATE TABLE d_nn4 (a INTEGER NOT NULL);
INSERT INTO d_nn4 VALUES (1);
UPDATE d_nn4 SET a = NULL;
SELECT * FROM d_nn4

query dml_exists error
CREATE TABLE d_ex AS SELECT 1 AS a;
CREATE TABLE d_ex AS SELECT 2 AS a;
SELECT * FROM d_ex

query dml_missing error
INSERT INTO d_nope VALUES (1);
SELECT 1

query dml_count_mismatch error
CREATE TABLE d_cm (a INTEGER, b INTEGER);
INSERT INTO d_cm VALUES (1);
SELECT * FROM d_cm

query dml_unknown_column error
CREATE TABLE d_uc (a INTEGER);
UPDATE d_uc SET zz = 1;
SELECT * FROM d_uc

query dml_insert_unknown_column error
CREATE TABLE d_iuc (a INTEGER);
INSERT INTO d_iuc (q) VALUES (1);
SELECT * FROM d_iuc

query dml_double_assign error
CREATE TABLE d_da (a INTEGER);
UPDATE d_da SET a = 1, a = 2;
SELECT * FROM d_da

query dml_cast_error error
CREATE TABLE d_ce (a INTEGER);
INSERT INTO d_ce VALUES ('abc');
SELECT * FROM d_ce

query dml_drop_missing error
DROP TABLE d_dm;
SELECT 1

query dml_writer
CREATE TABLE d_shared AS SELECT grp, sum(x) AS total FROM t GROUP BY grp;
SELECT count(*) AS n FROM d_shared

query dml_reader ordered
SELECT * FROM d_shared ORDER BY grp
