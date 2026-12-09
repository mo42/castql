# Table functions: range / generate_series.

query range_one ordered
SELECT * FROM range(4)

query range_two ordered
SELECT * FROM range(2, 6)

query range_step_down ordered
SELECT * FROM range(5, 0, -2)

query range_empty
SELECT * FROM range(3, 1)

query range_null
SELECT * FROM range(NULL)

query range_zero_step error
SELECT * FROM range(0, 5, 0)

query generate_series_one ordered
SELECT * FROM generate_series(3)

query generate_series_step ordered
SELECT * FROM generate_series(1, 7, 3)

query generate_series_down ordered
SELECT * FROM generate_series(10, 1, -4)

query range_dates ordered
SELECT * FROM range(DATE '2024-01-01', DATE '2024-01-04', INTERVAL 1 DAY)

query generate_series_ts ordered
SELECT * FROM generate_series(TIMESTAMP '2024-01-01', TIMESTAMP '2024-01-02', INTERVAL 6 HOUR)

query range_months ordered
SELECT * FROM range(DATE '2024-01-31', DATE '2024-06-01', INTERVAL 1 MONTH)

query range_ts_down ordered
SELECT * FROM generate_series(TIMESTAMP '2024-03-01', TIMESTAMP '2024-02-27', -INTERVAL 1 DAY)

query range_agg
SELECT count(*), sum(range), min(range), max(range) FROM range(1000000)

query range_alias ordered
SELECT x * x AS sq FROM range(1, 5) t(x)

query range_limit ordered
SELECT * FROM range(1000000000) LIMIT 3

query range_join
SELECT t.id, r.range FROM t JOIN range(1, 4) r ON t.id = r.range ORDER BY 1

query range_cross
SELECT a.range AS a, b.range AS b FROM range(2) a, range(3) b ORDER BY a, b

query range_tinyint ordered
SELECT * FROM range(1::TINYINT, 3)

query range_group
SELECT range % 3 AS k, count(*) FROM range(10) GROUP BY k ORDER BY k
