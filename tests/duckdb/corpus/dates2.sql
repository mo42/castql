# More date/time functions: epoch conversions, make_timestamp, age,
# date_sub, time_bucket, strptime, julian.

query epoch_fns
SELECT id, epoch_ms(ts) a, epoch_us(ts) b, epoch_ns(ts) c, epoch_ms(d) e, nanosecond(ts) f, era(d) g FROM ev ORDER BY id

query epoch_ms_from_int
SELECT epoch_ms(1700000000123) a, epoch_ms(-1) b, epoch_ms(0) c, make_timestamp(1700000000000000) d, make_timestamp(-1) e

query epoch_negative
SELECT epoch_ms(TIMESTAMP '1969-12-31 23:59:59.9995') a, epoch_us(TIMESTAMP '1969-12-31 23:59:59.999999') b, epoch_ms(DATE '1960-01-01') c

query make_timestamp_parts
SELECT make_timestamp(2024, 1, 2, 3, 4, 5.5) a, make_timestamp(2024, 1, 2, 3, 4, 59.9999999) b, make_timestamp(2024, 1, 2, 3, 4, 60) c, make_timestamp(2024, 2, 29, 23, 59, 0.000001) d

query make_timestamp_bad_date error
SELECT make_timestamp(2024, 2, 30, 0, 0, 0)

query make_timestamp_bad_hour error
SELECT make_timestamp(2024, 1, 2, 25, 4, 5)

query make_timestamp_columns
SELECT id, make_timestamp(year(d), month(d), day(d), id, id * 7, id * 1.25) FROM ev ORDER BY id

query age_fns
SELECT age(TIMESTAMP '2024-03-31 10:00', TIMESTAMP '2023-01-31 12:00') a, age(DATE '2024-02-29', DATE '2023-03-01') b, age(TIMESTAMP '2020-01-01', TIMESTAMP '2024-03-15 01:02:03') c, age(TIMESTAMP '2024-03-01', TIMESTAMP '2024-01-31') d, age(TIMESTAMP '2024-01-31', TIMESTAMP '2024-03-01') e

query age_columns
SELECT id, age(ts, TIMESTAMP '2023-11-30 12:30:00') a, age(d, DATE '2024-02-29') b FROM ev ORDER BY id

query date_sub_fns
SELECT date_sub('month', DATE '2024-01-31', DATE '2024-02-29') a, date_sub('year', TIMESTAMP '2020-02-29', TIMESTAMP '2024-02-28') b, date_sub('day', TIMESTAMP '2024-01-01 10:00', TIMESTAMP '2024-01-02 09:00') c, date_sub('hour', TIMESTAMP '2024-01-01 10:30', TIMESTAMP '2024-01-01 08:00') d, date_sub('quarter', DATE '2024-01-15', DATE '2023-02-01') e, date_sub('week', DATE '2024-01-01', DATE '2024-03-01') f, datesub('minute', TIMESTAMP '2024-01-01 00:00:59', TIMESTAMP '2024-01-01 00:02:58') g

query date_sub_columns
SELECT id, date_sub('month', d, DATE '2024-05-31') m, date_sub('day', ts, TIMESTAMP '2024-03-01') dd, date_sub('year', d, DATE '2020-02-29') y, date_sub('millisecond', ts, TIMESTAMP '2024-01-15 10:00:01') ms FROM ev ORDER BY id

query date_sub_month_ends
SELECT k, dt, date_sub('month', dt, DATE '2024-06-30') a, date_sub('month', DATE '2024-02-29', dt) b, date_sub('month', at_ts, TIMESTAMP '2024-06-30 12:00') c FROM days ORDER BY k

query time_bucket_fns
SELECT time_bucket(INTERVAL 1 WEEK, TIMESTAMP '2024-01-10 10:00') a, time_bucket(INTERVAL 1 MONTH, DATE '2024-05-17') b, time_bucket(INTERVAL 15 MINUTE, TIMESTAMP '2024-01-10 10:22:33') c, time_bucket(INTERVAL 1 DAY, TIMESTAMP '2024-01-10 10:00', INTERVAL 6 HOUR) d, time_bucket(INTERVAL 1 DAY, TIMESTAMP '2024-01-10 10:00', TIMESTAMP '2024-01-01 03:00') e, time_bucket(INTERVAL 3 MONTH, DATE '1999-02-01') f, time_bucket(INTERVAL 2 YEAR, TIMESTAMP '2023-05-05 05:05') g, time_bucket(INTERVAL 10 DAY, DATE '1999-12-25') h

query time_bucket_group
SELECT time_bucket(INTERVAL 1 MONTH, ts) AS m, count(*), sum(qty) FROM ev GROUP BY m ORDER BY m NULLS LAST

query time_bucket_columns
SELECT id, time_bucket(INTERVAL 1 WEEK, d) w, time_bucket(INTERVAL 90 MINUTE, ts) h, time_bucket(INTERVAL 1 MONTH, d, INTERVAL 14 DAY) o FROM ev ORDER BY id

query time_bucket_mixed error
SELECT time_bucket(INTERVAL '1 month 1 day', TIMESTAMP '2024-01-01')

query time_bucket_zero error
SELECT time_bucket(INTERVAL 0 DAY, TIMESTAMP '2024-01-01')

query strptime_fns
SELECT strptime('5/1/24 3:07 PM', '%m/%d/%y %I:%M %p') a, strptime('2024-01-02T03:04:05.123456', '%Y-%m-%dT%H:%M:%S.%f') b, strptime('2024-01-02 03:04:05.123', '%Y-%m-%d %H:%M:%S.%g') c, strptime('Tuesday, January 02 2024', '%A, %B %d %Y') d, strptime('2024 032', '%Y %j') e, strptime('70', '%y') f, strptime('69', '%y') g

query strptime_more
SELECT strptime('  2024-1-2', '%Y-%m-%d') a, strptime('12 AM', '%I %p') b, strptime('jan 5 2024', '%b %d %Y') c, strptime('100%', '%Y%%') d, strptime('2024/1/2', '%Y/%-m/%-d') e, strptime('2024-01-02 03:04:05.5', '%Y-%m-%d %H:%M:%S.%f') f, strptime('10:20', '%H:%M') g, strptime('12:30 pm', '%I:%M %p') h

query strptime_trailing error
SELECT strptime('2024-01-02 extra', '%Y-%m-%d')

query strptime_bad_month error
SELECT strptime('2024-13-02', '%Y-%m-%d')

query strptime_bad_day error
SELECT strptime('2024-02-30', '%Y-%m-%d')

query strptime_short error
SELECT strptime('2024-01-02 03:04', '%Y-%m-%d %H:%M:%S')

query try_strptime_fns
SELECT try_strptime('x', '%Y') a, try_strptime('2024-01-02', '%Y-%m-%d') b, try_strptime(NULL, '%Y') c, try_strptime(note, '%Y') d FROM days ORDER BY k

query strptime_column
SELECT k, strptime(strftime(at_ts, '%d.%m.%Y %H|%M|%S'), '%d.%m.%Y %H|%M|%S') = at_ts AS roundtrip FROM days ORDER BY k

query julian_fns
SELECT julian(DATE '2024-01-02') a, julian(TIMESTAMP '2024-01-02 12:00') b, julian(DATE '1970-01-01') c, julian(DATE '0001-01-01') d

query interval_units
SELECT to_milliseconds(5) a, to_microseconds(7) b, TIMESTAMP '2024-01-01' + to_milliseconds(1500) c

query current_date_type
SELECT typeof(current_date) a, typeof(today()) b, current_date = today() c, current_date > DATE '2024-01-01' d
