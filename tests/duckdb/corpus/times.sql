# The TIME type.

query time_literals
SELECT TIME '12:34:56' a, TIME '12:34:56.789' b, TIME '1:2:3' c, TIME '24:00:00' d, TIME '12:34' e, TIME '12:34:56.1234567' f

query time_casts
SELECT CAST(TIMESTAMP '2024-01-02 03:04:05.6' AS TIME) a, CAST('2024-01-02 03:04:05' AS TIME) b, CAST(TIME '12:34:56' AS VARCHAR) c, '07:08:09'::TIME d, TRY_CAST('25:00:00' AS TIME) e

query time_cast_bad error
SELECT CAST('25:00:00' AS TIME)

query time_to_timestamp error
SELECT CAST(TIME '12:00' AS TIMESTAMP)

query time_to_date error
SELECT CAST(TIME '12:00' AS DATE)

query time_arith
SELECT TIME '23:00' + INTERVAL 2 HOUR a, TIME '01:00' - INTERVAL 2 HOUR b, INTERVAL 1 DAY + TIME '01:00' c, TIME '00:00:00' - INTERVAL 1 MONTH d, TIME '10:00' + INTERVAL '1 day 1 hour' e, TIME '24:00:00' + INTERVAL 0 SECOND f, TIME '12:00' + INTERVAL '-30 hours' g

query time_date_add
SELECT DATE '2024-01-02' + TIME '03:04' a, TIME '03:04' + DATE '2024-01-02' b

query time_minus_time error
SELECT TIME '12:00' - TIME '13:30:00.5'

query time_plus_int error
SELECT TIME '12:00' + 5

query time_parts
SELECT hour(TIME '12:34:56.789') a, minute(TIME '12:34:56.789') b, second(TIME '12:34:56.789') c, millisecond(TIME '12:34:56.789') d, microsecond(TIME '12:34:56.789') e, epoch(TIME '12:34:56.789') f, date_part('hour', TIME '12:34:56') g, extract(minute FROM TIME '05:06:07') h

query time_year error
SELECT year(TIME '12:00')

query make_time_fns
SELECT make_time(1, 2, 3.5) a, make_time(1, 2, 60) b, make_time(23, 59, 59.999999) c

query make_time_bad error
SELECT make_time(25, 0, 0)

query time_diff
SELECT date_diff('minute', TIME '10:00', TIME '12:30') a, date_diff('hour', TIME '10:59', TIME '11:00') b, date_diff('second', TIME '12:00:01', TIME '12:00:00') c

query time_column
SELECT k, t, label, t + INTERVAL 90 MINUTE AS later, hour(t) h, t < TIME '12:00' AS morning FROM tm ORDER BY k

query time_order ordered
SELECT k, t FROM tm ORDER BY t NULLS FIRST, k

query time_group
SELECT t, count(*), string_agg(label, ',' ORDER BY k) FROM tm GROUP BY t ORDER BY t NULLS LAST

query time_minmax
SELECT min(t), max(t), count(DISTINCT t) FROM tm

query time_from_ts
SELECT id, ts::TIME AS tm, d + ts::TIME AS back FROM ev ORDER BY id

query time_join
SELECT a.k, b.k FROM tm a JOIN tm b ON a.t = b.t AND a.k < b.k ORDER BY 1, 2

query time_window
SELECT k, t, lag(t) OVER (ORDER BY t, k) AS prev FROM tm ORDER BY k

query time_typeof
SELECT typeof(TIME '12:00') a, typeof(t) b FROM tm LIMIT 1

query fraction_truncation
SELECT TIMESTAMP '2024-01-01 00:00:00.1234567' a, TIMESTAMP '2024-01-01 00:00:00.1234567890' b, TIME '00:00:00.9999999' c, CAST('2024-01-01 00:00:00.123456789' AS TIMESTAMP) d, CAST(s AS TIMESTAMP) e FROM (SELECT '2024-01-01 10:00:00.99999999' AS s)
