# Scalar functions and casts.

query string_functions
SELECT id, UPPER(s) AS u, LOWER(s) AS l, LENGTH(s) AS n, s || '!' AS e, SUBSTR(s, 2, 2) AS ss,
       REPLACE(s, 'a', 'A') AS r, concat(s, '-', id) AS c FROM t

query unicode_length
SELECT k, length(txt) AS n, substr(txt, 2, 3) AS s3 FROM str

query substr_negative
SELECT substr('hello', -2) AS a, substr('hello', 0, 2) AS b, substr('hello', 3) AS c

query trim
SELECT k, trim(txt) AS t1, ltrim(txt) AS t2, rtrim(txt) AS t3 FROM str

query quoted_csv
SELECT txt FROM str WHERE k = 2

query casts
SELECT id, CAST(x AS DOUBLE) / 4 AS f, CAST(y AS INTEGER) AS i, CAST(id AS VARCHAR) || 'x' AS t, y::VARCHAR AS yv FROM t

query cast_text_to_int
SELECT CAST('42' AS BIGINT) + 1 AS n, '3.5'::DOUBLE AS d, 'true'::BOOLEAN AS b

query cast_error error
SELECT CAST(s AS BIGINT) FROM t

query math
SELECT id, ABS(y) AS a, ROUND(y * 1.25, 1) AS r, -x AS n, floor(y) AS fl, ceil(y) AS ce FROM t

query math_more
SELECT sqrt(16) AS a, power(2, 10) AS b, round(2.5) AS c, round(-2.5) AS d, 7 % 3 AS e, -7 % 3 AS f, -7 // 2 AS g

query int_division_by_zero error
SELECT 1 // 0

query int_overflow error
SELECT n + n FROM big

query float_division_by_zero
SELECT 1 / 0 AS a

query double_format
SELECT 100.0::DOUBLE AS a, 1e21::DOUBLE AS b, 0.1::DOUBLE + 0.2::DOUBLE AS c, (100.0::DOUBLE)::VARCHAR AS d
