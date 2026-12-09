# Integer widths: TINYINT .. HUGEINT, UTINYINT .. UBIGINT, literal typing,
# promotion and per-width overflow.

query sum_hugeint
SELECT SUM(n) AS s FROM (SELECT n FROM big UNION ALL SELECT n FROM big) WHERE n > 0

query int_literal_types
SELECT typeof(1) AS a, typeof(3000000000) AS b, typeof(30000000000000000000) AS c, typeof(-2147483648) AS d, 170141183460469231731687303715884105727 AS e

query int_literal_overflow error
SELECT 2147483647 + 1

query int_literal_mul_overflow error
SELECT 100000 * 100000

query int_bigint_literal
SELECT 2147483647 + 1::BIGINT AS a, 3000000000 * 2 AS b

query int_widths
SELECT typeof(1::TINYINT + 1) AS a, typeof(1::TINYINT + 1000) AS b, typeof(1::SMALLINT * 2::TINYINT) AS c, typeof(1 + 1::BIGINT) AS d, typeof(1::UBIGINT + 1) AS e

query int_mixed_sign
WITH v AS (SELECT 1::UTINYINT a, 1::TINYINT b, 1::USMALLINT c, 1::SMALLINT d, 1::UINTEGER e, 1::INTEGER f, 1::UBIGINT g, 1::BIGINT h, 1::HUGEINT i)
SELECT typeof(a+b) AS ab, typeof(a+d) AS ad, typeof(c+b) AS cb, typeof(e+f) AS ef, typeof(g+h) AS gh, typeof(a+a) AS aa, typeof(g+i) AS gi, typeof(e+h) AS eh, typeof(a*b) AS mul, typeof(a//b) AS idiv, typeof(a%b) AS md, typeof(coalesce(a, b)) AS co FROM v

query int_tinyint_overflow error
SELECT 127::TINYINT + 1

query int_utinyint_overflow error
SELECT 255::UTINYINT + 1::UTINYINT

query int_unsigned_underflow error
SELECT 1::UTINYINT - 2::UTINYINT

query int_cast_overflow error
SELECT 3000000000::INTEGER

query int_cast_double_overflow error
SELECT 300.5::DOUBLE::TINYINT

query int_div_overflow error
SELECT (-128)::TINYINT // (-1)::TINYINT

query int_abs_overflow error
SELECT abs((-128)::TINYINT)

query int_casts
SELECT x::INTEGER AS i, x::SMALLINT AS s, x::TINYINT AS t, x::HUGEINT * 1000000000000000000000 AS h, x::UINTEGER AS u, typeof(x::INTEGER) AS ti FROM t

query int_sum_types
SELECT typeof(sum(1::INTEGER)) AS a, typeof(avg(1::INTEGER)) AS b, typeof(1::INTEGER / 2) AS c, typeof(7::INTEGER // 2) AS d, typeof(-(1::TINYINT)) AS e, typeof(abs(1::SMALLINT)) AS f, typeof(min(1::SMALLINT)) AS g, typeof(count(*)) AS h

query int_compare_mixed
SELECT x FROM t WHERE x::TINYINT < 30::UBIGINT AND x::UTINYINT >= 0::TINYINT

query int_case_literal
SELECT typeof(CASE WHEN true THEN 1::TINYINT ELSE 5 END) AS a, typeof(CASE WHEN true THEN 1::TINYINT ELSE 500 END) AS b, typeof(coalesce(NULL, 1::TINYINT, 1)) AS c

query int_decimal_mix
SELECT typeof(1.5 + 1::INTEGER) AS a, 1.5 + 1::INTEGER AS av, typeof(1.5 + 1::HUGEINT) AS b, typeof(1::TINYINT * 2.25) AS c, 1::TINYINT * 2.25 AS cv

query int_text_cast
SELECT '42'::TINYINT + 1 AS a, '-5'::HUGEINT AS b, CAST('12' AS USMALLINT) AS c

query int_text_cast_overflow error
SELECT '300'::TINYINT

query int_group_hugeint
SELECT x::HUGEINT AS h, count(*) AS n FROM t GROUP BY 1 ORDER BY 1 NULLS LAST

query int_join_widths
SELECT a.id, b.id FROM t a JOIN u b ON a.id::TINYINT = b.id::BIGINT ORDER BY 1, 2
