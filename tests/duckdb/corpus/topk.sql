# ORDER BY ... LIMIT (top-k with a bounded heap).

query topk_basic ordered
SELECT id, x FROM t ORDER BY x DESC LIMIT 3

query topk_nulls_first ordered
SELECT id, x FROM t ORDER BY x NULLS FIRST, id LIMIT 3

query topk_nulls_last_desc ordered
SELECT id, y FROM t ORDER BY y DESC NULLS LAST, id LIMIT 4

query topk_multi_key ordered
SELECT grp, id FROM t ORDER BY grp DESC NULLS FIRST, id DESC LIMIT 4

query topk_strings ordered
SELECT s FROM t ORDER BY s LIMIT 2

query topk_offset ordered
SELECT id FROM t ORDER BY id LIMIT 2 OFFSET 3

query topk_offset_past_end ordered
SELECT id FROM t ORDER BY id LIMIT 2 OFFSET 10

query topk_limit_exceeds_rows ordered
SELECT id FROM t ORDER BY id DESC LIMIT 100

query topk_limit_zero
SELECT id FROM t ORDER BY id LIMIT 0

query topk_hidden_key ordered
SELECT id FROM t ORDER BY y DESC NULLS LAST, id LIMIT 2

query topk_aggregate ordered
SELECT grp, count(*) AS n FROM t GROUP BY grp ORDER BY n DESC, grp NULLS LAST LIMIT 2

query topk_large ordered
SELECT range, (range * 7919) % 1000 AS k FROM range(200000) ORDER BY k DESC, range LIMIT 5

query topk_large_offset ordered
SELECT range FROM range(200000) ORDER BY (range * 104729) % 100003, range LIMIT 3 OFFSET 1000

query topk_subquery
SELECT sum(range) FROM (SELECT range FROM range(100000) ORDER BY range DESC LIMIT 10)

query topk_nested_limit ordered
SELECT * FROM (SELECT id, x FROM t ORDER BY x DESC NULLS LAST LIMIT 4) ORDER BY id LIMIT 2

query topk_dates ordered
SELECT id, ts FROM ev ORDER BY ts DESC NULLS FIRST LIMIT 3

query topk_cte ordered
WITH r AS (SELECT range AS v FROM range(1000)) SELECT v FROM r ORDER BY v % 10, v DESC LIMIT 4
