# DATE, TIMESTAMP, INTERVAL and DECIMAL (step 5), string_agg.

query date_literals
SELECT DATE '2024-01-15' AS d, TIMESTAMP '2024-01-15 10:00:00.5' AS ts, TIMESTAMP '2024-01-01 10:00:00.123456' AS us

query date_plus_interval
SELECT DATE '2024-01-15' + INTERVAL 1 DAY AS a, DATE '2024-01-31' + INTERVAL 1 MONTH AS b, DATE '2024-03-31' - INTERVAL 1 MONTH AS c, '2024-01-01'::DATE + INTERVAL '36 hours' AS e

query date_int_arith
SELECT DATE '2024-01-01' + 1 AS a, DATE '2024-03-01' - 1 AS b, DATE '2024-03-01' - DATE '2024-01-01' AS c

query timestamp_diff
SELECT TIMESTAMP '2024-01-02 01:00:00' - TIMESTAMP '2024-01-01 00:00:00' AS a, TIMESTAMP '2024-01-02' - DATE '2024-01-01' AS b

query interval_text
SELECT INTERVAL '1 year 2 months 3 days 04:05:06.789' AS a, INTERVAL '-1 day' AS b, INTERVAL '0 days' AS c, INTERVAL '25 hours' AS d, INTERVAL '1.5 days' AS e, INTERVAL 90 MINUTE AS f, INTERVAL '1 month' * 3 AS g, INTERVAL '2 years 13 months' AS h, INTERVAL '-90 minutes' AS i, INTERVAL '1.5 seconds' AS j, -INTERVAL 1 DAY AS k, INTERVAL 1 DAY / 2 AS l

query interval_compare
SELECT INTERVAL 1 MONTH = INTERVAL 30 DAY AS a, INTERVAL 36 HOUR > INTERVAL 1 DAY AS b

query interval_column
SELECT id, INTERVAL (qty) DAY AS iv, d + INTERVAL (qty) DAY AS later FROM ev

query seed_dates
SELECT id, d, ts, price, d + 7 AS week_later, ts + INTERVAL '1 hour' AS ts1 FROM ev

query seed_inferred
SELECT k, dt, at_ts, dt + 1 AS next_day, date_part('year', at_ts) AS y FROM days

query date_filter
SELECT id FROM ev WHERE d >= '2024-01-15' AND d < DATE '2024-03-01'

query ts_filter
SELECT id FROM ev WHERE ts BETWEEN '2024-01-01' AND '2024-02-01'

query date_vs_ts
SELECT id FROM ev WHERE d < TIMESTAMP '2024-01-15 00:00:01'

query string_to_int_implicit2
SELECT id FROM t WHERE x > '15' AND id IN ('1', '2', '4', '5')

query implicit_bad_string error
SELECT id FROM t WHERE x = 'abc'

query date_parts
SELECT id, year(d) AS y, month(d) AS m, day(d) AS dd, quarter(d) AS q, dayofweek(d) AS dow, isodow(d) AS idow, dayofyear(d) AS doy, week(d) AS w, yearweek(d) AS yw, hour(ts) AS h, minute(ts) AS mi, second(ts) AS s, date_part('millisecond', ts) AS ms, date_part('microsecond', ts) AS us FROM ev

query extract_forms
SELECT id, extract(year FROM d) AS y, extract(month FROM ts) AS m, extract(epoch FROM ts) AS ep, extract(dow FROM d) AS dow, epoch(d) AS ed FROM ev

query century_parts
SELECT date_part('century', DATE '2000-05-01') AS c, date_part('millennium', DATE '2000-05-01') AS m, date_part('decade', DATE '2024-05-01') AS d, date_part('isoyear', DATE '2024-12-30') AS iy

query date_trunc_parts
SELECT id, date_trunc('month', d) AS m, date_trunc('year', ts) AS y, date_trunc('week', d) AS w, date_trunc('quarter', ts) AS q, date_trunc('hour', ts) AS h, date_trunc('day', ts) AS dd, date_trunc('decade', d) AS dec FROM ev

query date_diff_parts
SELECT id, date_diff('day', d, DATE '2024-12-31') AS dd, date_diff('month', d, DATE '2024-12-31') AS mm, date_diff('year', d, DATE '2025-01-01') AS yy, date_diff('week', d, DATE '2024-12-31') AS ww, date_diff('hour', ts, TIMESTAMP '2024-06-01 00:00:00') AS hh, datediff('quarter', d, DATE '2024-12-31') AS qq FROM ev

query strftime_forms
SELECT id, strftime(ts, '%Y/%m/%d %H:%M:%S %a %b %j') AS a, strftime(d, '%A %B %-d %y %I %p') AS b, strftime(ts, '%f') AS c FROM ev

query date_names
SELECT id, monthname(d) AS mn, dayname(d) AS dn, last_day(d) AS ld, last_day(ts) AS lt FROM ev

query make_date_fn
SELECT make_date(2024, 2, 29) AS a, make_date(2023, 12, 31) AS b

query make_date_bad error
SELECT make_date(2023, 2, 29) AS a

query date_group
SELECT date_trunc('month', d) AS m, count(*) AS n, sum(price) AS revenue FROM ev GROUP BY 1 ORDER BY 1 NULLS LAST

query date_order
SELECT id, d FROM ev ORDER BY d DESC NULLS LAST, id

query date_minmax
SELECT min(d) AS a, max(d) AS b, min(ts) AS c, max(ts) AS d, count(DISTINCT d) AS n FROM ev

query date_join
SELECT a.id, b.id AS other FROM ev a JOIN ev b ON a.d = b.d + 14 ORDER BY 1

query date_cast_text
SELECT CAST(d AS VARCHAR) AS a, CAST('2024-01-05 10:00' AS DATE) AS b, CAST(ts AS DATE) AS c, CAST(d AS TIMESTAMP) AS e, d || '' AS f, CAST(INTERVAL 1 DAY AS VARCHAR) AS g FROM ev

query cast_text_to_date_runtime
SELECT CAST(cat || '' AS VARCHAR) AS c, CAST(CASE WHEN id > 0 THEN '2024-0' || id || '-01' END AS DATE) AS d FROM ev

query cast_bad_date error
SELECT CAST(CASE WHEN id > 0 THEN 'nope' END AS DATE) AS d FROM ev

query date_case_coalesce
SELECT id, coalesce(d, DATE '1970-01-01') AS d, CASE WHEN id > 3 THEN ts ELSE d END AS mixed FROM ev

query date_union
SELECT d FROM ev UNION SELECT DATE '1999-12-31'

query decimal_literals
SELECT 1.50 AS a, 1.5 * 2 AS b, 0.1 + 0.2 AS c, 1.5 + 1 AS d, 0.05 AS e, -1.5 AS f, 1.5 * 1.5 * 1.5 AS g, 123456789012345678901234567890.5 AS h

query decimal_round
SELECT round(2.345, 2) AS a, round(2.5) AS b, floor(2.7) AS c, ceil(2.1) AS d, round(-1.25, 1) AS e, round(15.5, -1) AS f, round(1.25, 5) AS g, abs(-1.50) AS h, floor(-2.5) AS i

query decimal_casts
SELECT (2.5)::INT AS a, (-2.5)::BIGINT AS b, 123.456::DECIMAL(10,1) AS c, '1.5'::DECIMAL(5,2) AS d, 2::DECIMAL(5,2) AS e, 1.5::DOUBLE AS f, CAST(1.555 AS DECIMAL(3,1)) AS g, CAST(0.1 AS DOUBLE) * 3 AS h

query decimal_cast_overflow error
SELECT CAST(12345 AS DECIMAL(3,1)) AS a

query decimal_mixed
SELECT 7.5 // 2 AS a, 7.5 % 2 AS b, 1.5 / 2 AS c, 1.5 + 1e0 AS d, 1.5 = 1.50 AS e, 2.50 > 2 AS f, sqrt(2.25) AS g

query decimal_column
SELECT id, price, price * qty AS total, price + 1 AS p1, price - 0.005 AS p2, -price AS neg, round(price, 1) AS r, price::INTEGER AS i, price::DOUBLE AS dbl, price > 5 AS big FROM ev

query decimal_aggs
SELECT cat, sum(price) AS s, avg(price) AS a, min(price) AS lo, max(price) AS hi, sum(price * qty) AS rev FROM ev GROUP BY cat

query decimal_global_sum
SELECT sum(price) AS s, sum(1.25) AS c FROM ev

query decimal_window
SELECT id, sum(price) OVER (ORDER BY id) AS run, sum(price) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) AS mov FROM ev

query decimal_group_key
SELECT price, count(*) AS n FROM ev GROUP BY price

query decimal_coalesce
SELECT id, coalesce(price, 0) AS p, coalesce(price, 0.5) AS q FROM ev

query decimal_join
SELECT a.id, b.id AS other FROM ev a JOIN ev b ON a.price = b.price * 1 ORDER BY 1

query decimal_union
SELECT 1.5 AS x UNION ALL SELECT 2.25 UNION ALL SELECT 3

query sum_bigint_wide
SELECT SUM(n) AS s FROM (SELECT n FROM big UNION ALL SELECT n FROM big)

query string_agg_basic
SELECT grp, string_agg(s, ',') AS ss FROM t GROUP BY grp

query string_agg_order
SELECT grp, string_agg(s, '-' ORDER BY s DESC) AS ss, string_agg(s ORDER BY id) AS si FROM t GROUP BY grp

query string_agg_ints
SELECT string_agg(id, ';' ORDER BY id DESC) AS ids FROM t

query string_agg_empty
SELECT string_agg(s, ',') AS ss FROM t WHERE id > 100

query cast_ts_text_to_date_runtime
SELECT id, CAST(CAST(ts AS VARCHAR) AS DATE) AS d FROM ev

query decimal_literal_cast
SELECT CAST(2.5 AS INTEGER) AS i
