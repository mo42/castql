# GROUPING SETS, ROLLUP, CUBE and grouping().

query gs_rollup
SELECT grp, sum(x) AS s, count(*) AS n FROM t GROUP BY ROLLUP (grp) ORDER BY grp NULLS LAST, s

query gs_rollup_two
SELECT grp, b, sum(x) AS s FROM t GROUP BY ROLLUP (grp, b) ORDER BY grp NULLS LAST, b NULLS LAST, s

query gs_cube
SELECT grp, b, count(*) AS n, grouping(grp) AS gg, grouping(b) AS gb, grouping(grp, b) AS gx FROM t GROUP BY CUBE (grp, b) ORDER BY gx, grp NULLS LAST, b NULLS LAST

query gs_sets
SELECT grp, b, sum(x) AS s FROM t GROUP BY GROUPING SETS ((grp), (b), ()) ORDER BY grp NULLS LAST, b NULLS LAST, s

query gs_sets_mixed
SELECT grp, b, count(*) AS n FROM t GROUP BY grp, ROLLUP (b) ORDER BY grp NULLS LAST, b NULLS LAST, n

query gs_grouping_plain
SELECT grp, grouping(grp) AS g, count(*) AS n FROM t GROUP BY grp ORDER BY grp NULLS LAST

query gs_having
SELECT grp, sum(x) AS s FROM t GROUP BY ROLLUP (grp) HAVING sum(x) > 50 ORDER BY s

query gs_grouping_filter
SELECT grp, b, sum(x) AS s FROM t GROUP BY CUBE (grp, b) HAVING grouping(grp, b) = 3 OR (grp = 'a' AND grouping(b) = 0) ORDER BY grp NULLS LAST, b NULLS LAST

query gs_expr_keys
SELECT x > 20 AS big, grp, count(*) AS n FROM t GROUP BY ROLLUP (x > 20, grp) ORDER BY big NULLS LAST, grp NULLS LAST, n

query gs_aggs
SELECT grp, avg(y) AS a, min(s) AS mn, string_agg(s, ',' ORDER BY s) AS l, median(x) AS m FROM t GROUP BY ROLLUP (grp) ORDER BY grp NULLS LAST

query gs_empty_set_only
SELECT count(*) AS n, sum(x) AS s FROM t GROUP BY ()

query gs_window
SELECT grp, sum(x) AS s, rank() OVER (ORDER BY sum(x) DESC) AS r FROM t GROUP BY ROLLUP (grp) ORDER BY r, grp NULLS LAST

query gs_cube_three
SELECT grp, b, x > 30 AS big, count(*) AS n FROM t GROUP BY CUBE (grp, b, x > 30) ORDER BY grp NULLS LAST, b NULLS LAST, big NULLS LAST, n

query gs_subquery
SELECT * FROM (SELECT grp, sum(x) AS s FROM t GROUP BY ROLLUP (grp)) WHERE grp IS NULL OR s > 30 ORDER BY grp NULLS LAST
