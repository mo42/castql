# Aggregates beyond count/sum/avg/min/max/string_agg: FILTER, DISTINCT,
# statistics, quantiles, arg_min/arg_max, first/last, bit and boolean
# aggregates, also as window functions.

query agg_filter
SELECT count(*) FILTER (WHERE x > 10) AS a, sum(x) FILTER (WHERE grp = 'a') AS b, avg(y) FILTER (WHERE b) AS c, count(*) AS d, min(x) FILTER (WHERE false) AS e FROM t

query agg_filter_grouped
SELECT grp, count(*) FILTER (WHERE x IS NOT NULL) AS a, max(id) FILTER (WHERE y > 0) AS b, string_agg(s, '|') FILTER (WHERE s <> 'bar') AS c FROM t GROUP BY grp ORDER BY grp

query agg_filter_null
SELECT count(*) FILTER (WHERE NULL) AS a, count(*) FILTER (WHERE b) AS b FROM t

query agg_distinct
SELECT sum(DISTINCT v) AS a, avg(DISTINCT v) AS b, count(DISTINCT v) AS c, length(string_agg(DISTINCT w, ',')) AS d FROM (VALUES (1, 'x'), (2, 'y'), (2, 'x'), (NULL, 'z'), (3, NULL), (1, 'y')) t(v, w)

query agg_distinct_grouped
SELECT k, sum(DISTINCT v) AS s, count(DISTINCT v) AS c FROM (VALUES (1, 5), (1, 5), (1, 6), (2, 7), (2, NULL)) t(k, v) GROUP BY k ORDER BY k

query agg_count_if
SELECT count_if(x > 10) AS a, countif(b) AS b, typeof(count_if(true)) AS t FROM t

query agg_count_if_empty
SELECT count_if(x > 100) AS a, count_if(NULL) AS b FROM t WHERE false

query agg_bool
SELECT bool_and(b) AS a, bool_or(b) AS b, bool_and(x > 0) AS c, bool_or(x > 100) AS d FROM t

query agg_bool_grouped
SELECT grp, bool_and(b) AS a, bool_or(b) AS b FROM t GROUP BY grp ORDER BY grp

query agg_arg_max
SELECT arg_max(id, x) AS a, arg_min(s, x) AS b, max_by(id, y) AS c, min_by(grp, y) AS d, argmax(s, id) AS e, argmin(id, s) AS f FROM t

query agg_arg_max_ties
SELECT arg_max(id, x) AS a, arg_min(id, x) AS b FROM (VALUES (1, 5), (2, 5), (NULL, 7), (4, NULL), (5, 1), (6, 1)) t(id, x)

query agg_median
SELECT median(x) AS a, median(y) AS b, median(x::DECIMAL(10,2)) AS c, median(1::TINYINT) AS d, median(s) AS e, typeof(median(x)) AS t FROM t

query agg_quantile
SELECT quantile_cont(x, 0.25) AS a, quantile_disc(x, 0.5) AS b, quantile(x, 0.5) AS c, quantile_cont(x::DECIMAL(10,2), 0.3) AS d, quantile_disc(y, 0.5) AS e, quantile_cont(x, 0) AS f, quantile_cont(x, 1) AS g, quantile_cont(x, -0.25) AS h FROM t

query agg_quantile_even
SELECT quantile_disc(v, 0.5) a, median(v) b, quantile_disc(v, 0.25) c, quantile_disc(v, 0.75) d, quantile_disc(v, 0.6) e, quantile_disc(v, 0.0) f, quantile_disc(v, 1.0) g, median(v::DECIMAL(4,1)) h, quantile_cont(v, 0.6) i FROM (VALUES (1), (2), (3), (4)) t(v)

query agg_quantile_range error
SELECT quantile_cont(x, 1.5) FROM t

query agg_percentile_within
SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY x) AS a, percentile_disc(0.5) WITHIN GROUP (ORDER BY x DESC) AS b, percentile_cont(0.25) WITHIN GROUP (ORDER BY y DESC) AS c, mode() WITHIN GROUP (ORDER BY grp) AS d FROM t

query agg_quantile_grouped
SELECT k, median(v) AS m, quantile_disc(v, 0.9) AS q FROM (VALUES (1, 1.5), (1, 2.5), (1, 10.0), (2, 4.0), (3, NULL)) t(k, v) GROUP BY k ORDER BY k

query agg_variance
SELECT stddev(x) AS a, stddev_samp(x) AS b, stddev_pop(x) AS c, var_samp(x) AS d, variance(x) AS e, var_pop(x) AS f, stddev(y) AS g FROM t

query agg_variance_small
SELECT stddev(v) AS a, stddev_pop(v) AS b, var_samp(v) AS c, var_pop(v) AS d FROM (VALUES (1)) t(v)

query agg_variance_grouped
SELECT grp, var_pop(x) AS a, stddev_samp(y) AS b FROM t GROUP BY grp ORDER BY grp

query agg_mode
SELECT mode(grp) AS a, mode(b) AS b FROM t

# (Ties are unspecified in DuckDB.)
query agg_mode_counts
SELECT mode(v) AS a, mode(w) AS b FROM (VALUES (1, 'x'), (2, 'y'), (2, 'y'), (1, NULL), (3, NULL), (2, NULL)) t(v, w)

query agg_first_last
SELECT first(x) AS a, last(x) AS b, any_value(x) AS c, arbitrary(s) AS d FROM t

query agg_first_last_nulls
SELECT first(y) a, last(y) b, any_value(y) c, first(s) d FROM t WHERE id >= 2

query agg_product
SELECT product(x) AS a, product(y) AS b, geomean(x) AS c, geometric_mean(id) AS d, fsum(y) AS e, sumkahan(x) AS f FROM t

query agg_cov
SELECT corr(x, y) AS a, covar_pop(x, y) AS b, covar_samp(x, y) AS c, regr_slope(y, x) AS d, regr_intercept(y, x) AS e, regr_r2(y, x) AS f, regr_count(y, x) AS g, regr_avgx(y, x) AS h, regr_avgy(y, x) AS i, regr_sxx(y, x) AS j, regr_syy(y, x) AS k, regr_sxy(y, x) AS l FROM t

query agg_cov_degenerate
SELECT corr(x, y) AS a, regr_r2(y, x) AS b, regr_slope(y, x) AS c, covar_samp(x, y) AS d FROM (VALUES (1, 2), (1, 3)) t(x, y)

query agg_cov_const_y
SELECT corr(x, y) AS a, regr_r2(y, x) AS b FROM (VALUES (1, 2), (2, 2)) t(x, y)

query agg_cov_empty
SELECT corr(x, y) AS a, regr_count(y, x) AS b, covar_pop(x, y) AS c FROM t WHERE false

query agg_moments
SELECT skewness(x) AS a, kurtosis(x) AS b, kurtosis_pop(x) AS c, entropy(x) AS d, entropy(grp) AS e FROM t

query agg_moments_small
SELECT skewness(v) AS a, kurtosis(v) AS b FROM (VALUES (1), (2)) t(v)

query agg_entropy
SELECT entropy(v) AS a FROM (VALUES (1), (1), (NULL), (2)) t(v)

query agg_bit
SELECT bit_and(x) AS a, bit_or(x) AS b, bit_xor(x) AS c, bit_or(id::TINYINT) AS d, typeof(bit_and(id::SMALLINT)) AS t FROM t

query agg_approx_count_distinct
SELECT approx_count_distinct(grp) AS a, approx_count_distinct(x) AS b FROM t

query agg_empty_global
SELECT bool_and(b) b, arg_max(id, x) c, mode(x) d, first(x) e, stddev(x) f, product(x) g, median(x) h, bit_or(x) i, entropy(x) j FROM t WHERE false

query agg_new_in_having
SELECT grp FROM t GROUP BY grp HAVING median(x) > 15 AND count_if(b) >= 1 ORDER BY grp

query agg_window_new
SELECT id, median(x) OVER (ORDER BY id) AS a, stddev_pop(x) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS b, arg_max(id, x) OVER () AS c, count_if(b) OVER (PARTITION BY grp) AS d, first(x) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) AS e FROM t ORDER BY id

query agg_order_insensitive
SELECT median(x ORDER BY id) AS a, arg_max(id, x ORDER BY y) AS b FROM t

# ---- ORDER BY inside aggregates

query agg_first_ordered
SELECT grp, first(s ORDER BY x DESC), last(id ORDER BY y), first(x ORDER BY id DESC NULLS FIRST) FROM t GROUP BY grp ORDER BY grp NULLS LAST

query agg_first_ordered_global
SELECT first(s ORDER BY id DESC), last(s ORDER BY x NULLS FIRST), any_value(s ORDER BY y DESC NULLS LAST), arbitrary(id ORDER BY s) FROM t

query agg_string_agg_distinct_ordered
SELECT string_agg(DISTINCT grp, '|' ORDER BY grp DESC) AS a, string_agg(s, ',' ORDER BY b NULLS FIRST, id DESC) AS b FROM t

query agg_ordered_filter
SELECT first(s ORDER BY x DESC) FILTER (WHERE x < 50), last(id ORDER BY id) FILTER (WHERE b) FROM t

query agg_ordered_two_keys
SELECT k, first(txt ORDER BY length(txt) DESC, k) FROM (SELECT k % 2 AS k, txt FROM str) GROUP BY k ORDER BY k

query agg_unordered_order_by
SELECT sum(x ORDER BY id), count(*), max(s ORDER BY id DESC) FROM t
