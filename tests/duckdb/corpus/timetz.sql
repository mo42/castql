query ttz_literals
SELECT TIMETZ '10:30:00+02' AS a, TIMETZ '10:30:00.123456+05:45' AS b, TIMETZ '10:30:00-00:30' AS c, '10:30:00+02:30:15'::TIMETZ AS d, TIMETZ '10:30:00Z' AS e, TIMETZ '23:59:59.5 -03' AS f

query ttz_text ordered
SELECT CAST(TIMETZ '10:30:00+02' AS VARCHAR) AS a, CAST(TIMETZ '10:30:00+02' AS TIME) AS b, typeof(TIMETZ '10:30:00+02') AS t

query ttz_order ordered
SELECT t, t::VARCHAR AS s FROM (VALUES (TIMETZ '10:30:00+02'), (TIMETZ '08:30:00+00'), (TIMETZ '09:30:00+01'), (TIMETZ '01:00:00+02'), (TIMETZ '23:30:00-01'), (TIMETZ '00:00:00+00'), (TIMETZ '23:00:00+00')) v(t) ORDER BY t

query ttz_compare
SELECT TIMETZ '10:30:00+02' < TIMETZ '09:00:00+00' AS a, TIMETZ '10:30:00+02' = TIMETZ '08:30:00+00' AS b, TIMETZ '10:30:00+02' = TIMETZ '10:30:00+02:00' AS c, TIMETZ '10:30:00+02' > TIMETZ '08:30:00+00' AS d

query ttz_group
SELECT count(DISTINCT t) AS n, min(t) AS lo, max(t) AS hi FROM (VALUES (TIMETZ '10:30:00+02'), (TIMETZ '08:30:00+00'), (TIMETZ '10:30:00+02'), (TIMETZ '08:31:00+00')) v(t)

query ttz_group_by
SELECT t, count(*) AS n FROM (VALUES (TIMETZ '10:30:00+02'), (TIMETZ '08:30:00+00'), (TIMETZ '10:30:00+02')) v(t) GROUP BY t

query ttz_arith
SELECT TIMETZ '23:30:00+02' + INTERVAL 1 HOUR AS a, TIMETZ '00:30:00+02' - INTERVAL 1 HOUR AS b, INTERVAL 90 MINUTE + TIMETZ '10:00:00-05' AS c, DATE '2024-07-01' + TIMETZ '10:30:00+02' AS d, TIMETZ '10:30:00+05:30' + DATE '2024-01-01' AS e

query ttz_parts
SELECT extract(hour FROM TIMETZ '10:30:05.5+02') AS h, minute(TIMETZ '10:30:05.5+02') AS m, date_part('second', TIMETZ '10:30:05.5+02') AS s, date_part('microsecond', TIMETZ '10:30:05.5+02') AS us, epoch(TIMETZ '10:30:00+02') AS e, extract(timezone FROM TIMETZ '10:30:00-05:30') AS tz, date_part('timezone_hour', TIMETZ '10:30:00-05:30') AS tzh, date_part('timezone_minute', TIMETZ '10:30:00-05:30') AS tzm

query ttz_casts
SELECT CAST(TIMESTAMP '2024-07-01 10:00:00' AS TIMETZ) AS a, CAST(TIMESTAMPTZ '2024-07-01 10:00:00+00' AS TIMETZ) AS b, CAST(TIMESTAMPTZ '2024-01-05 10:00:00+00' AS TIMETZ) AS c, CAST(TIME '10:30:00' AS TIMETZ) IS NOT NULL AS d

query ttz_no_offset
SELECT TIMETZ '10:30:00' = CAST(TIME '10:30:00' AS TIMETZ) AS a, TIMETZ '10:30:00'::TIME AS b

query ttz_timezone
SELECT timezone('UTC', TIMETZ '10:30:00+02') AS a, timezone('Asia/Kolkata', TIMETZ '23:00:00+00') AS b

query ttz_current_time
SELECT typeof(current_time) AS t, current_time IS NOT NULL AS a, typeof(get_current_time()) AS u, CAST(get_current_time() AS TIME) <= TIME '24:00:00' AS b

query ttz_nulls
SELECT t, t + INTERVAL 1 HOUR AS p, t IS NULL AS n FROM (VALUES (TIMETZ '10:30:00+02'), (NULL)) v(t)

query ttz_list
SELECT [TIMETZ '10:30:00+02', NULL] AS l, list(t ORDER BY t) AS s, {'t': TIMETZ '01:02:03-04'} AS st FROM (VALUES (TIMETZ '10:30:00+02'), (TIMETZ '08:31:00+00')) v(t)

query ttz_join
SELECT a.t, b.n FROM (VALUES (TIMETZ '10:30:00+02')) a(t) JOIN (VALUES (TIMETZ '10:30:00+02:00', 1), (TIMETZ '08:30:00+00', 2)) b(t, n) ON a.t = b.t

query ttz_window ordered
SELECT t, row_number() OVER (ORDER BY t DESC) AS r, lag(t) OVER (ORDER BY t) AS p FROM (VALUES (TIMETZ '10:30:00+02'), (TIMETZ '08:31:00+00'), (TIMETZ '05:00:00-04')) v(t) ORDER BY t

query ttz_bad error
SELECT TIMETZ '10:30:00 PST'

query ttz_bad_cast error
SELECT TIMETZ '10:30:00+02'::TIMESTAMPTZ

query ttz_bad_offset error
SELECT '10:30:00+16'::TIMETZ

query ttz_minus error
SELECT TIMETZ '10:30:00+02' - TIMETZ '08:30:00+00'

query ttz_pq_source
SELECT t, n FROM (VALUES (TIMETZ '08:30:00+00', 1), (TIMETZ '23:59:59.25Z', 2), (NULL, 3)) v(t, n)

query ttz_parquet_upstream
SELECT t, t::VARCHAR AS s, typeof(t) AS ty FROM ttz_pq_source

query tb_zone
SELECT time_bucket(INTERVAL 1 DAY, TIMESTAMPTZ '2024-03-31 05:00:00+00', 'America/New_York') AS a, time_bucket(INTERVAL 1 HOUR, TIMESTAMPTZ '2024-03-31 05:30:00+00', 'Asia/Kolkata') AS b, time_bucket(INTERVAL 1 MONTH, TIMESTAMPTZ '2024-03-31 23:30:00+00', 'Europe/Berlin') AS c, time_bucket(INTERVAL 1 DAY, TIMESTAMPTZ '2024-03-31 05:00:00+00') AS d

query tb_zone_column
SELECT z, time_bucket(INTERVAL 6 HOUR, TIMESTAMPTZ '2024-10-27 03:30:00+00', z) AS b FROM (VALUES ('UTC'), ('Europe/Berlin'), ('America/Los_Angeles'), ('Australia/Adelaide')) v(z)

query tb_zone_week
SELECT time_bucket(INTERVAL 1 WEEK, ts, 'Pacific/Auckland') AS w, count(*) AS n FROM range(TIMESTAMPTZ '2024-01-01 00:00:00+00', TIMESTAMPTZ '2024-02-01 00:00:00+00', INTERVAL 13 HOUR) r(ts) GROUP BY 1

query ttz_json
SELECT to_json(TIMETZ '10:30:00+02') AS a, to_json([TIMETZ '10:30:00-05:30']) AS b, json_object('t', TIMETZ '01:00:00Z') AS c, CAST('"10:30:00+02"'::JSON AS TIMETZ) AS d
