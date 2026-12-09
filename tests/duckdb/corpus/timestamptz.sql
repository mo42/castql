query tz_seed
SELECT * FROM tz

query tz_seed_types
SELECT typeof(ts) AS t FROM tz LIMIT 1

query tz_literals
SELECT TIMESTAMPTZ '2024-03-10 12:34:56.789+02' AS a, TIMESTAMPTZ '2024-07-01 00:00:00' AS b, TIMESTAMP WITH TIME ZONE '2024-01-01 00:00:00 America/New_York' AS c, TIMESTAMPTZ '1800-01-01 00:00:00Z' AS d, TIMESTAMPTZ '2024-07-01 00:00:00+05:30' AS e, '2024-01-01T10:00:00.5-03:30'::TIMESTAMPTZ AS f, TIMESTAMPTZ '2024-01-01' AS g

query tz_dst_edges
SELECT TIMESTAMPTZ '2024-03-31 02:30:00' AS gap, TIMESTAMPTZ '2024-10-27 02:30:00' AS overlap, epoch(TIMESTAMPTZ '2024-10-27 02:30:00') AS e, CAST(TIMESTAMP '2024-03-31 02:30:00' AS TIMESTAMPTZ) AS g2

query tz_casts
SELECT CAST(ts AS TIMESTAMP) AS a, CAST(ts AS DATE) AS b, CAST(ts AS VARCHAR) AS c, CAST(CAST(ts AS TIMESTAMP) AS TIMESTAMPTZ) = ts AS d, CAST(DATE '2024-01-02' AS TIMESTAMPTZ) AS e FROM tz

query tz_bad_cast error
SELECT CAST(TIMESTAMPTZ '2024-01-02 03:04:05+01' AS TIME)

query tz_compare
SELECT id FROM tz WHERE ts > TIMESTAMP '2024-03-31 03:00:00' AND ts < TIMESTAMPTZ '2024-12-01 00:00:00+00'

query tz_compare_mixed
SELECT TIMESTAMPTZ '2024-01-02 03:04:05+00' = TIMESTAMP '2024-01-02 04:04:05' AS a, TIMESTAMPTZ '2024-01-01 00:00:00+01' = DATE '2024-01-01' AS b, greatest(TIMESTAMPTZ '2024-01-01 10:00:00+00', TIMESTAMP '2024-01-01 12:00:00') AS c

query tz_arith
SELECT id, ts + INTERVAL 1 DAY AS a, ts + INTERVAL 24 HOUR AS b, ts - INTERVAL '1 month' AS c, INTERVAL 2 HOUR + ts AS d, ts - TIMESTAMPTZ '2024-01-01 00:00:00+00' AS e FROM tz

query tz_arith_dst
SELECT TIMESTAMPTZ '2024-03-30 12:00:00+00' + INTERVAL 1 DAY AS a, TIMESTAMPTZ '2024-03-30 12:00:00+00' + INTERVAL 24 HOUR AS b, TIMESTAMPTZ '2024-03-31 12:00:00+00' - TIMESTAMPTZ '2024-03-30 12:00:00+00' AS c, TIMESTAMPTZ '2024-01-01 10:00:00+00' + INTERVAL '1 month 2 days 3 hours' AS d

query tz_parts
SELECT id, year(ts) AS y, month(ts) AS m, day(ts) AS d, hour(ts) AS h, minute(ts) AS mi, extract(hour FROM ts) AS eh, date_part('timezone', ts) AS tz, extract(timezone_hour FROM ts) AS tzh, date_part('timezone_minute', ts) AS tzm, dayname(ts) AS dn, last_day(ts) AS ld, epoch(ts) AS ep, epoch_ms(ts) AS ems FROM tz

query tz_trunc
SELECT id, date_trunc('day', ts) AS d, date_trunc('month', ts) AS m, date_trunc('hour', ts) AS h, time_bucket(INTERVAL 1 DAY, ts) AS b FROM tz

query tz_diff
SELECT date_diff('day', TIMESTAMPTZ '2024-03-30 23:30:00+00', TIMESTAMPTZ '2024-03-31 00:30:00+00') AS a, date_diff('hour', TIMESTAMPTZ '2024-03-31 00:00:00+00', TIMESTAMPTZ '2024-03-31 03:00:00+00') AS b, date_sub('day', TIMESTAMPTZ '2024-03-30 12:00:00+00', TIMESTAMPTZ '2024-03-31 11:30:00+00') AS c, age(TIMESTAMPTZ '2024-03-31 00:30:00+00', TIMESTAMPTZ '2024-01-01 00:00:00+00') AS d

query tz_strftime
SELECT id, strftime(ts, '%Y-%m-%d %H:%M:%S %z %Z') AS a, strftime('%c', ts) AS b FROM tz

query tz_strptime
SELECT strptime('2024-01-02 03:04:05 +0130', '%Y-%m-%d %H:%M:%S %z') AS a, strptime('2024-07-02 03:04:05 -05:00', '%Y-%m-%d %H:%M:%S %z') AS b, strptime('2024-07-02 03:04:05+0545', '%Y-%m-%d %H:%M:%S%z') AS c, try_strptime('nope', '%Y-%m-%d %z') AS d, strptime('2024-07-02 03:04 America/Chicago', '%Y-%m-%d %H:%M %Z') AS e

query tz_at_time_zone
SELECT TIMESTAMPTZ '2024-01-01 00:00:00+00' AT TIME ZONE 'UTC' AS a, TIMESTAMPTZ '2024-01-01 00:00:00+00' AT TIME ZONE 'America/Los_Angeles' AS b, TIMESTAMP '2024-01-01 00:00:00' AT TIME ZONE 'America/Los_Angeles' AS c, timezone('Asia/Kolkata', TIMESTAMPTZ '2024-07-01 12:00:00+00') AS d, timezone('Australia/Lord_Howe', TIMESTAMP '2024-07-01 12:00:00') AS e

query tz_unknown_zone error
SELECT TIMESTAMPTZ '2024-01-01 00:00:00+00' AT TIME ZONE 'Mars/Olympus'

query tz_make
SELECT make_timestamptz(2024, 1, 2, 3, 4, 5.5) AS a, make_timestamptz(2024, 7, 2, 3, 4, 5, 'UTC') AS b, to_timestamp(1700000000) AS c, to_timestamp(1.5) AS d

query tz_now
SELECT typeof(now()) AS a, typeof(current_timestamp) AS b, now() = current_timestamp AS c, now() > TIMESTAMPTZ '2024-01-01 00:00:00+00' AS d, CAST(now() AS DATE) = current_date AS e, get_current_timestamp() = transaction_timestamp() AS f

query tz_group_sort ordered
SELECT ts, count(*) AS n, min(id) AS i FROM (SELECT id, ts FROM tz UNION ALL SELECT id, ts + INTERVAL 0 HOUR FROM tz) s GROUP BY ts ORDER BY ts NULLS FIRST

query tz_agg
SELECT min(ts) AS a, max(ts) AS b, count(DISTINCT ts) AS c, arg_max(note, ts) AS d FROM tz

query tz_window ordered
SELECT id, ts, lag(ts) OVER (ORDER BY ts) AS prev, ts - lag(ts) OVER (ORDER BY ts) AS gap FROM tz WHERE ts IS NOT NULL ORDER BY ts

query tz_range
SELECT * FROM range(TIMESTAMPTZ '2024-03-30 12:00:00+00', TIMESTAMPTZ '2024-04-01 12:00:00+00', INTERVAL 1 DAY)

query tz_series
SELECT * FROM generate_series(TIMESTAMPTZ '2024-10-26 22:00:00+00', TIMESTAMPTZ '2024-10-27 03:00:00+00', INTERVAL 1 HOUR)

query tz_join
SELECT a.id, b.id AS bid FROM tz a JOIN tz b ON a.ts = b.ts + INTERVAL 30 MINUTE

query tz_hash
SELECT hash(TIMESTAMPTZ '2024-01-01 00:00:00+00') AS h

query tz_through_query
SELECT id, ts FROM tz_seed WHERE ts IS NOT NULL

query tz_cte
WITH x AS (SELECT ts, ts + INTERVAL 1 HOUR AS later FROM tz) SELECT max(later) - min(ts) AS span FROM x

query tz_strptime_z error
SELECT strptime('2024-07-02 03:04:05 Z', '%Y-%m-%d %H:%M:%S %z')

query tz_sub_negative
SELECT TIMESTAMPTZ '2024-03-30 12:00:00+00' - TIMESTAMPTZ '2024-03-31 12:00:00+00' AS a, TIMESTAMPTZ '2024-10-27 12:00:00+00' - TIMESTAMPTZ '2024-10-26 12:00:00+00' AS b, TIMESTAMPTZ '2024-10-27 00:30:00+00' - TIMESTAMPTZ '2024-10-26 23:30:00+00' AS c

query tz_parquet
SELECT id, ts, plain, typeof(ts) AS t, typeof(plain) AS p FROM pq_tz

query tz_parquet_agg
SELECT date_trunc('day', ts) AS d, count(*) AS n FROM pq_tz GROUP BY d
