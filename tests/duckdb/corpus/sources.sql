# Multi-file reads (globs, lists), read_csv / read_parquet options.

query glob_csv
SELECT * FROM 'seeds/files/a*.csv'

query glob_csv_function
SELECT a, b FROM read_csv('seeds/files/a?.csv') WHERE b IS NOT NULL

query glob_filename
SELECT * FROM read_csv('seeds/files/a*.csv', filename=true)

query glob_filename_named
SELECT src, count(*) AS n FROM read_csv('seeds/files/a*.csv', filename='src') GROUP BY src

query glob_recursive_union
SELECT * FROM read_csv('seeds/files/**/a*.csv', union_by_name=true)

query glob_list
SELECT * FROM read_csv(['seeds/files/a1.csv', 'seeds/files/a2.csv'])

query glob_class
SELECT * FROM 'seeds/files/a[!1].csv'

query glob_no_match error
SELECT * FROM 'seeds/files/nomatch*.csv'

query glob_parquet
SELECT id, src FROM 'seeds/files/p*.parquet'

query glob_parquet_union
SELECT * FROM read_parquet('seeds/files/p*.parquet', union_by_name=true, filename=true)

query glob_parquet_list
SELECT count(*) AS n, sum(id) AS s FROM read_parquet(['seeds/files/p1.parquet', 'seeds/files/p2.parquet'])

query csv_sniff_delim
SELECT * FROM 'seeds/files/semi.csv'

query csv_delim_nullstr
SELECT * FROM read_csv('seeds/files/semi.csv', delim=';', nullstr='NULL')

query csv_nullstr_list
SELECT * FROM read_csv('seeds/files/semi.csv', sep=';', nullstr=['NULL', 'c'])

query csv_no_header
SELECT * FROM read_csv('seeds/files/noheader.csv', header=false)

query csv_columns
SELECT * FROM read_csv('seeds/files/noheader.csv', header=false, columns={'id': 'INTEGER', 'name': 'VARCHAR', 'day': 'DATE'})

query csv_names_types
SELECT * FROM read_csv('seeds/files/semi.csv', delim=';', names=['p', 'q'], types={'z': 'VARCHAR'})

query csv_dtypes_list
SELECT * FROM read_csv('seeds/files/a1.csv', dtypes=['VARCHAR', 'VARCHAR'])

query csv_all_varchar
SELECT * FROM read_csv('seeds/files/semi.csv', delim=';', all_varchar=true)

query csv_skip_comment
SELECT * FROM read_csv('seeds/files/odd.csv', comment='#', skip=1, delim='|')

query csv_escape_tab
SELECT * FROM read_csv('seeds/files/esc.tsv', delim='\t', escape='\')

query csv_bad_option error
SELECT * FROM read_csv('seeds/files/a1.csv', frobnicate=true)

query remote_http_csv
SELECT * FROM '$HTTP/seeds/files/a1.csv'

query remote_http_parquet
SELECT id, src FROM read_parquet('$HTTP/seeds/files/p2.parquet')

query remote_http_options
SELECT * FROM read_csv('$HTTP/seeds/files/semi.csv', delim=';', nullstr='NULL')

query remote_s3_list
SELECT a, b FROM read_csv(['s3://seeds/files/a1.csv', 's3://seeds/files/a2.csv'])

query remote_s3_parquet
SELECT count(*) AS n, sum(id) AS s FROM 's3://seeds/files/p1.parquet'

query remote_join_local
SELECT r.a, l.src FROM '$HTTP/seeds/files/a1.csv' r JOIN 'seeds/files/p1.parquet' l ON r.a = l.id

query remote_missing error
SELECT * FROM '$HTTP/seeds/files/nope.csv'

query sqlite_items
SELECT * FROM sqlite_scan('seeds/files/shop.db', 'items')

query sqlite_join
SELECT i.name, sum(o.n) AS n FROM sqlite_scan('seeds/files/shop.db', 'orders') o LEFT JOIN sqlite_scan('seeds/files/shop.db', 'items') i ON i.id = o.item_id GROUP BY i.name

query sqlite_quoted
SELECT "Mixed Case", x FROM sqlite_scan('seeds/files/shop.db', 'odd name')

query sqlite_filter_types
SELECT id, added + 1 AS next_day, seen, price * qty AS total FROM sqlite_scan('seeds/files/shop.db', 'items') WHERE id < 3

query sqlite_missing_table error
SELECT * FROM sqlite_scan('seeds/files/shop.db', 'nope')

query xlsx_default
SELECT * FROM 'seeds/files/book.xlsx'

query xlsx_function
SELECT name, amount * 2 AS twice, day + 1 AS next FROM read_xlsx('seeds/files/book.xlsx') WHERE paid

query xlsx_sheet
SELECT * FROM read_xlsx('seeds/files/book.xlsx', sheet='other')

query xlsx_range_no_header
SELECT * FROM read_xlsx('seeds/files/book.xlsx', header=false, range='A1:B3')

query xlsx_all_varchar
SELECT * FROM read_xlsx('seeds/files/book.xlsx', all_varchar=true)

query xlsx_no_header_detected
SELECT * FROM read_xlsx('seeds/files/edge.xlsx')

query xlsx_stop_at_empty
SELECT * FROM read_xlsx('seeds/files/edge.xlsx', all_varchar=true, stop_at_empty=false)

query xlsx_timestamp
SELECT * FROM read_xlsx('seeds/files/edge.xlsx', sheet='times')

query xlsx_offset_range
SELECT * FROM read_xlsx('seeds/files/edge.xlsx', sheet='offset')

query xlsx_bad_cell error
SELECT * FROM read_xlsx('seeds/files/edge.xlsx', sheet='bad')

query xlsx_missing_sheet error
SELECT * FROM read_xlsx('seeds/files/book.xlsx', sheet='nope')

# JSON: newline-delimited, arrays, sequences, records=false, options.

query json_ndjson
SELECT * FROM 'seeds/files/people.ndjson'

query json_fields
SELECT id, addr.city, addr.zip, tags[1] AS t1, len(tags) AS nt, d + 1 AS next_day, extra FROM read_json('seeds/files/people.ndjson') WHERE ok IS NOT NULL

query json_array
SELECT * FROM 'seeds/files/arr.json'

query json_array_fields
SELECT a, o.k, o.j, c[2] AS c2, h, t FROM read_json('seeds/files/arr.json', format='array')

query json_scalars
SELECT * FROM read_json('seeds/files/scalars.ndjson')

query json_lists
SELECT json, len(json) AS n FROM read_ndjson('seeds/files/lists.ndjson')

query json_escapes
SELECT * FROM 'seeds/files/esc.ndjson'

query json_glob
SELECT * FROM 'seeds/files/js/*.json'

query json_glob_filename
SELECT k, v, w, filename FROM read_json('seeds/files/js/*.json', filename=true)

query json_concatenated
SELECT * FROM read_json('seeds/files/concat.json', format='unstructured')

query json_columns
SELECT * FROM read_json('seeds/files/people.ndjson', columns={'id': 'INTEGER', 'name': 'VARCHAR', 'score': 'DECIMAL(6,2)', 'tags': 'VARCHAR[]'})

query json_records_false
SELECT json FROM read_json('seeds/files/js/p1.json', records=false)

query json_agg
SELECT ok, count(*) AS n, sum(score) AS s, list(name ORDER BY id) AS names FROM 'seeds/files/people.ndjson' GROUP BY ok

query json_unnest
SELECT id, unnest(tags) AS tag FROM 'seeds/files/people.ndjson'

query json_remote
SELECT * FROM read_json('$HTTP/seeds/files/arr.json')

query json_intermediate_base
SELECT id, tags, addr, extra FROM 'seeds/files/people.ndjson'

query json_intermediate_ref
SELECT id, addr.city, list_sum(extra) AS s FROM json_intermediate_base

query json_bad_format error
SELECT * FROM read_json('seeds/files/people.ndjson', format='array')

# Compressed files (by extension or compression=) and Hive partitioning.

query compressed_gzip_csv
SELECT * FROM 'seeds/files/gz.csv.gz'

query compressed_zstd_csv
SELECT * FROM read_csv('seeds/files/zs.csv.zst', delim=';')

query compressed_multi_member
SELECT * FROM 'seeds/files/multi.csv.gz'

query compressed_option
SELECT * FROM read_csv('seeds/files/gz.csv.gz', compression='gzip')

query compressed_json
SELECT * FROM 'seeds/files/j.ndjson.gz'

query compressed_remote
SELECT * FROM '$HTTP/seeds/files/gz.csv.gz'

query hive_csv
SELECT * FROM 'seeds/files/hive/*/*/*.csv'

query hive_filter
SELECT id, region FROM 'seeds/files/hive/**/*.csv' WHERE year = 2024 AND region <> 'us'

query hive_filename
SELECT * FROM read_csv('seeds/files/hive/*/*/*.csv', filename=true)

query hive_off
SELECT * FROM read_csv('seeds/files/hive/*/*/*.csv', hive_partitioning=false)

query hive_types
SELECT id, year, typeof(year) AS t FROM read_csv('seeds/files/hive/*/*/*.csv', hive_types={'year': 'INTEGER'}) WHERE year > 2023

query hive_no_autocast
SELECT id, year, typeof(year) AS t FROM read_csv('seeds/files/hive/*/*/*.csv', hive_types_autocast=false)

query hive_decode_null_override
SELECT *, typeof(d) AS t FROM 'seeds/files/hive2/*/*/*.csv'

query hive_parquet
SELECT * FROM 'seeds/files/hivepq/*/*.parquet'

query hive_agg
SELECT year, region, count(*) AS n, sum(id) AS s FROM 'seeds/files/hive/*/*/*.csv' GROUP BY ALL

# Glob patterns over s3:// (ListObjectsV2 against the harness's server).

query s3_glob_csv
SELECT * FROM 's3://seeds/files/a*.csv'

query s3_glob_recursive
SELECT * FROM read_csv('s3://seeds/files/**/a*.csv', union_by_name=true, filename=true)

query s3_glob_parquet
SELECT src, count(*) AS n FROM 's3://seeds/files/p*.parquet' GROUP BY src

query s3_glob_hive
SELECT * FROM 's3://seeds/files/hive/*/*/*.csv'

query s3_glob_json
SELECT k FROM read_json('s3://seeds/files/js/*.json')

query s3_glob_none error
SELECT * FROM 's3://seeds/files/zz*.csv'
