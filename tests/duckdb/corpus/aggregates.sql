# Grouping and aggregation.

query group_by
SELECT grp, COUNT(*) AS n, COUNT(x) AS nx, SUM(x) AS sx, AVG(y) AS ay, MIN(s) AS mn, MAX(y) AS mx FROM t GROUP BY grp

query global_agg
SELECT COUNT(*) AS n, SUM(x) AS sx, MIN(y) AS mn, AVG(x) AS ax, count() AS c2 FROM t

query global_agg_empty
SELECT COUNT(*) AS n, SUM(v) AS sv, MAX(v) AS mv FROM e

query group_empty
SELECT id, COUNT(*) AS n FROM e GROUP BY id

query having_count
SELECT grp, SUM(x) AS sx FROM t GROUP BY grp HAVING COUNT(*) > 1

query group_by_expression
SELECT x > 25 AS big, COUNT(*) AS n FROM t GROUP BY x > 25

query group_by_position
SELECT grp, COUNT(*) AS n FROM t GROUP BY 1

query group_by_alias
SELECT coalesce(grp, '?') AS g, COUNT(*) AS n FROM t GROUP BY g

query group_by_all
SELECT grp, b, COUNT(*) AS n FROM t GROUP BY ALL

query count_distinct
SELECT COUNT(DISTINCT grp) AS g, COUNT(DISTINCT t.id) AS i FROM u, t

query order_by_aggregate ordered
SELECT grp FROM t GROUP BY grp ORDER BY SUM(x) DESC NULLS LAST

query agg_of_expression
SELECT grp, SUM(x * 2 + 1) AS s, MAX(length(s)) AS l FROM t GROUP BY grp

query expression_over_aggs
SELECT grp, SUM(x) / COUNT(*) AS avg1, COALESCE(MAX(x), 0) + 1 AS m FROM t GROUP BY grp

query having_without_select
SELECT grp FROM t GROUP BY grp HAVING MAX(y) > 1

query min_max_text
SELECT MIN(label) AS a, MAX(label) AS b FROM u

query not_grouped error
SELECT grp, x FROM t GROUP BY grp

query nested_agg error
SELECT SUM(COUNT(*)) FROM t
