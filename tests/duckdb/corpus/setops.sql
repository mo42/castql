# Set operations.

query union_distinct
SELECT id, label AS s FROM u UNION SELECT id, s FROM t

query union_all
SELECT id FROM u UNION ALL SELECT id FROM t UNION ALL SELECT x FROM t

query union_order_limit ordered
SELECT id FROM u UNION SELECT id FROM t ORDER BY id DESC LIMIT 3

query union_widening
SELECT id FROM u UNION ALL SELECT y FROM t

query intersect_basic
SELECT id FROM t INTERSECT SELECT id FROM u

query except_basic
SELECT id FROM t EXCEPT SELECT id FROM u

query intersect_all
SELECT id FROM u INTERSECT ALL SELECT id FROM (VALUES (2), (2), (2), (4)) v(id)

query except_all
SELECT id FROM u EXCEPT ALL SELECT id FROM (VALUES (2), (7)) v(id)

query intersect_nulls
SELECT x FROM t INTERSECT SELECT CAST(w / 10 AS BIGINT) FROM u

query except_nulls_distinct
SELECT grp FROM t EXCEPT SELECT label FROM u

query intersect_multi_col_widen
SELECT id, x FROM t INTERSECT SELECT id, w / 10 FROM u

query except_order ordered
SELECT id FROM t EXCEPT SELECT id FROM u ORDER BY id DESC

query setop_precedence
SELECT id FROM t UNION SELECT id FROM u INTERSECT SELECT 7

query except_in_cte
WITH a AS (SELECT id FROM t EXCEPT SELECT id FROM u) SELECT count(*) AS n FROM a
