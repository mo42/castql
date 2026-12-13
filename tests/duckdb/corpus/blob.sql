query blob_literals
SELECT '\xAA\x01abc'::BLOB AS a, BLOB 'it''s "q" \x5C' AS b, ''::BLOB AS c, typeof('a'::BLOB) AS t, typeof('a'::BYTEA) AS u

query blob_text
SELECT ('\xAA\x01abc'::BLOB)::VARCHAR AS a, CAST(BLOB '\x7F\x1F ~' AS VARCHAR) AS b, '\xaa'::BLOB::VARCHAR AS c

query blob_compare
SELECT BLOB 'ab' < BLOB 'b' AS a, BLOB '\xFF' > BLOB 'a' AS b, 'abc'::BLOB = 'abc' AS c, BLOB 'a' IN (BLOB 'a') AS d, BLOB 'b' BETWEEN BLOB 'a' AND BLOB 'c' AS e

query blob_concat
SELECT BLOB 'a' || BLOB '\x00' AS a, 'x' || BLOB 'y' AS b, typeof(BLOB 'a' || BLOB 'b') AS t, typeof('x' || BLOB 'y') AS u

query blob_functions
SELECT octet_length('\xAAab'::BLOB) AS n, encode('é') AS e, decode(BLOB '\xC3\xA9') AS d, hex(BLOB '\xAAb') AS h, to_hex(BLOB 'ab') AS h2, unhex('41FF') AS u, from_hex('6162') AS u2, to_base64(BLOB 'abc') AS b64, from_base64('YWJj') AS f, to_base64(BLOB 'ab') AS b2, from_base64('YQ==') AS f2, hex('abc') AS h3

query blob_hashes
SELECT md5(BLOB 'abc') AS m, sha256(BLOB 'abc') AS s, hash(BLOB 'abc') AS h, hash(BLOB 'abc') = hash('abc') AS same

query blob_aggs
SELECT max(b) AS hi, min(b) AS lo, count(DISTINCT b) AS n, list(b ORDER BY b) AS l FROM (VALUES (BLOB 'a'), (BLOB '\xFF'), (BLOB 'a'), (NULL)) v(b)

query blob_group_order ordered
SELECT b, count(*) AS n FROM (VALUES (BLOB '\x01'), (BLOB 'z'), (BLOB '\x01'), (BLOB '\xFE')) v(b) GROUP BY b ORDER BY b DESC

query blob_nested
SELECT [BLOB '\x01a', BLOB 'x y', BLOB '', NULL] AS l, {'b': BLOB '\x01', 'c': BLOB 'it''s'} AS s, MAP {'k': BLOB '\xFF'} AS m, [BLOB 'a,b'] AS l2

query blob_json
SELECT to_json(BLOB '\x01a') AS a, to_json([BLOB '\x01a']) AS b, to_json({'b': BLOB 'x'}) AS c

query blob_case_coalesce
SELECT CASE WHEN true THEN BLOB 'a' ELSE 'b' END AS a, coalesce(NULL, BLOB 'q') AS b, typeof([BLOB 'x', 'y']) AS t

query blob_try_cast
SELECT TRY_CAST('\xZZ' AS BLOB) AS a, TRY_CAST('ok' AS BLOB) AS b

query blob_join
SELECT a.k, b.v FROM (VALUES (BLOB '\x01', 1), (BLOB '\x02', 2)) a(k, n) JOIN (VALUES (BLOB '\x02', 'two')) b(k, v) ON a.k = b.k

query blob_pq_source
SELECT * FROM (VALUES (1, BLOB '\x00\xFFab'), (2, NULL), (3, BLOB '')) v(id, b)

query blob_parquet_upstream
SELECT id, b, typeof(b) AS t, octet_length(b) AS n FROM blob_pq_source

query blob_bad_escape error
SELECT '\xZZ'::BLOB

query blob_non_ascii error
SELECT 'é'::BLOB

query blob_decode_bad error
SELECT decode(BLOB '\xFF')

query blob_no_arith error
SELECT BLOB 'a' + 1

query blob_no_like error
SELECT BLOB 'abc' LIKE 'a%'

query blob_no_int_cast error
SELECT CAST(BLOB 'abc' AS INT)
