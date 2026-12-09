# Scalar functions and operators beyond the basics: math, bit operations,
# strings, Unicode case mapping, similarity, hashes, patterns, regular
# expressions and format/printf.

# ---------------------------------------------------------------- math

query math_unary
SELECT ln(2.0) AS a, log10(1000) AS b, log2(8) AS c, exp(1) AS d, sin(0.5) AS e, cos(0.5) AS f, tan(0.5) AS g, asin(0.5) AS h, acos(0.5) AS i, atan(0.5) AS j, cot(0.5) AS k, cbrt(27) AS l, degrees(pi()) AS m, radians(180) AS n

query math_log
SELECT log(100) AS a, log(2, 8) AS b, ln(0) AS c, atan2(1, 2) AS d, gamma(5) AS e, lgamma(10) AS f

query math_special
SELECT isnan('nan'::DOUBLE) AS a, isinf(ln(0)) AS b, isfinite(1.5) AS c, isnan(1) AS d

query math_sign
SELECT sign(-3) AS a, sign(0) AS b, sign(2.5) AS c, sign(-0.5::DOUBLE) AS d, typeof(sign(5::BIGINT)) AS t, sign(x) AS sx FROM t ORDER BY id

query math_trunc
SELECT trunc(5::TINYINT) AS a, trunc(2.567) AS b, trunc(-2.567) AS c, trunc(-2.5::DOUBLE) AS d, typeof(trunc(2.567)) AS t, trunc(y) AS ty FROM t ORDER BY id

query math_even
SELECT even(2.1) AS a, even(-2.1) AS b, even(4) AS c, even(0) AS d

query math_gcd_lcm
SELECT gcd(12, 18) AS a, lcm(4, 6) AS b, gcd(-12, 18) AS c, lcm(0, 5) AS d, greatest_common_divisor(7, 3) AS e, typeof(gcd(1::TINYINT, 2)) AS t

query math_factorial
SELECT factorial(0) AS a, factorial(5) AS b, factorial(30) AS c, typeof(factorial(3)) AS t

query math_greatest_least
SELECT greatest(1, 5, 3) AS a, least(1, 5, 3) AS b, greatest(1, 2.5, NULL) AS c, least('b', 'a', 'c') AS d, greatest(NULL::INT, NULL) AS e, greatest(x, 15) AS gx, least(y, 2.0) AS ly FROM t ORDER BY id

query math_mod_func
SELECT mod(7, 3) AS a, mod(-7, 3) AS b, mod(x, 7) AS c FROM t ORDER BY id

query math_power_ops
SELECT 2 ** 3 AS a, 2 ^ 3 AS b, 2 ** 3 ** 2 AS c, -2 ^ 2 AS d, 2 * 3 ^ 2 AS e, typeof(2 ^ 2) AS t

query math_abs_op
SELECT @(-5) AS a, @x AS b FROM t ORDER BY id

# ------------------------------------------------------------ bitwise

query bit_ops
SELECT 5 & 3 AS a, 5 | 3 AS b, xor(5, 3) AS c, ~5 AS d, 1 << 4 AS e, 256 >> 2 AS f, (-8) >> 1 AS g

query bit_types
SELECT typeof(5::SMALLINT & 3) AS a, typeof(5::TINYINT | 3::BIGINT) AS b, typeof(~5::TINYINT) AS c, typeof(1::TINYINT << 2::BIGINT) AS d, 255::UTINYINT >> 1 AS e, ~0::UTINYINT AS f

query bit_count
SELECT bit_count(5) AS a, bit_count(-1) AS b, bit_count(255::UTINYINT) AS c, bit_count(-1::BIGINT) AS d, typeof(bit_count(5::BIGINT)) AS t

query bit_shift_overflow error
SELECT 1 << 31

query bit_shift_tinyint_overflow error
SELECT 1::TINYINT << 7

query bit_shift_negative error
SELECT 1 << -1

query bit_shift_range error
SELECT 1 << 32

query bit_columns
SELECT id & 1 AS a, id | 8 AS b, id << 2 AS c, x >> 1 AS d FROM t ORDER BY id

# ------------------------------------------------------------ strings

query str_upper_lower_unicode
SELECT upper(txt) AS u, lower(txt) AS l FROM str ORDER BY k

query str_case_special
SELECT upper('ß') AS a, lower('Σ') AS b, upper('ǆ') AS c, lower('İ') AS d, upper('ﬀ') AS e, lower('ΑΒΓ') AS f, upper('straße') AS g

query str_strlen
SELECT strlen('héllo') AS a, length('héllo') AS b, bit_length('héllo') AS c

query str_left_right
SELECT left('héllo', 2) AS a, right('héllo', 3) AS b, left('abc', -1) AS c, right('abc', -1) AS d, left('abc', -5) AS e, right('abc', 10) AS f, left(txt, 3) AS g FROM str ORDER BY k

query str_pad
SELECT lpad('ab', 5, 'xy') AS a, rpad('ab', 5, 'xy') AS b, lpad('abcdef', 3, 'x') AS c, rpad('é', 3, 'ö') AS d, lpad('ab', 0, 'x') AS e, lpad('ab', -1, 'x') AS f

query str_pad_empty error
SELECT lpad('ab', 5, '')

query str_repeat_reverse
SELECT repeat('ab', 3) AS a, repeat('ab', 0) AS b, repeat('ab', -1) AS c, reverse('héllo') AS d, reverse('') AS e

query str_predicates
SELECT starts_with('hello', 'he') AS a, prefix('hello', 'lo') AS b, ends_with('hello', 'lo') AS c, suffix('hello', 'he') AS d, contains('hello', 'll') AS e, contains('hello', '') AS f, 'hello' ^@ 'hel' AS g

query str_strpos
SELECT strpos('héllo', 'l') AS a, instr('hello', 'z') AS b, position('lo' IN 'hello') AS c, strpos('abc', '') AS d, typeof(strpos('a', 'a')) AS t

query str_split_part
SELECT split_part('a,b,c', ',', 2) AS a, split_part('a,b,c', ',', -1) AS b, split_part('a,b,c', ',', 5) AS c, split_part('abc', '', 2) AS d, split_part('a,,c', ',', 2) AS e, split_part('a,b', ',', 0) AS f

query str_ascii_chr
SELECT ascii('A') AS a, ascii('é') AS b, unicode('€') AS c, ord('z') AS d, chr(65) AS e, chr(8364) AS f, ascii('') AS g, typeof(ascii('a')) AS t

query str_trim_chars
SELECT trim('xxhixx', 'x') AS a, ltrim('xxhixx', 'x') AS b, rtrim('xxhixx', 'x') AS c, trim(BOTH 'xy' FROM 'xyhiyx') AS d, trim(LEADING 'x' FROM 'xxhi') AS e, trim(TRAILING 'x' FROM 'hixx') AS f, trim('ééaé', 'é') AS g

query str_translate
SELECT translate('hello', 'el', 'ip') AS a, translate('hello', 'lo', 'x') AS b, translate('héllo', 'é', 'e') AS c

query str_similarity
SELECT levenshtein('kitten', 'sitting') AS a, damerau_levenshtein('ca', 'abc') AS b, hamming('karolin', 'kathrin') AS c, editdist3('abc', 'abd') AS d, mismatches('abc', 'abd') AS e, levenshtein('', 'abc') AS f

query str_jaro_jaccard
SELECT round(jaccard('hello', 'help'), 6) AS a, round(jaro_similarity('martha', 'marhta'), 6) AS b, round(jaro_winkler_similarity('martha', 'marhta'), 6) AS c, jaro_similarity('', '') AS d, jaro_similarity('abc', 'xyz') AS e, round(jaro_winkler_similarity('dixon', 'dicksonx'), 6) AS f

query str_hamming_mismatch error
SELECT hamming('abc', 'ab')

query str_hashes
SELECT md5('') AS a, md5('hello') AS b, sha1('hello') AS c, sha256('hello') AS d, sha256('') AS e, md5(txt) AS f FROM str ORDER BY k

query str_concat_ws
SELECT concat_ws('-', 'a', 'b', 'c') AS a, concat_ws('-', 'a', NULL, 'c') AS b, concat_ws(NULL, 'a', 'b') AS c, concat_ws('-', 1, 2.5, true) AS d, concat_ws(', ', s, grp) AS e FROM t ORDER BY id

# ------------------------------------------------------------ patterns

query pat_glob
SELECT 'hello' GLOB 'h*o' AS a, 'hello' GLOB 'h?llo' AS b, 'hello' GLOB 'H*' AS c, 'hello' NOT GLOB 'x*' AS d, 'hello' GLOB 'h[a-f]llo' AS e, 'hello' GLOB 'h[!a-f]llo' AS f, 'a*b' GLOB 'a\*b' AS g, 'é' GLOB '?' AS h

query pat_like_escape
SELECT 'a%c' LIKE 'a!%c' ESCAPE '!' AS a, 'abc' LIKE 'a!%c' ESCAPE '!' AS b, 'a_c' LIKE 'a#_c' ESCAPE '#' AS c, 'A%C' ILIKE 'a!%c' ESCAPE '!' AS d, 'a%c' NOT LIKE 'a!%c' ESCAPE '!' AS e

query pat_tilde_ops
SELECT 'abc' ~~ 'a%' AS a, 'abc' !~~ 'a%' AS b, 'ABC' ~~* 'a%' AS c, 'ABC' !~~* 'x%' AS d

query pat_similar_to
SELECT 'abc' SIMILAR TO 'a.c' AS a, 'abc' SIMILAR TO 'b' AS b, 'abc' NOT SIMILAR TO 'a.*' AS c

# --------------------------------------------------- regular expressions

query re_matches
SELECT regexp_matches('hello', 'l+') AS a, regexp_matches('hello', '^l') AS b, regexp_matches('HELLO', 'hel', 'i') AS c, 'abc' ~ 'b' AS d, 'abc' !~ 'b' AS e, 'ABC' ~* 'b' AS f

query re_full_match
SELECT regexp_full_match('hello', 'h.*o') AS a, regexp_full_match('hello', 'ell') AS b, regexp_full_match('HELLO', 'h.*', 'i') AS c

query re_replace
SELECT regexp_replace('hello', 'l', 'L') AS a, regexp_replace('hello', 'l', 'L', 'g') AS b, regexp_replace('abc', '(b)', '[\1]') AS c, regexp_replace('a1b22c', '[0-9]+', '#', 'g') AS d, regexp_replace('abc', 'x*', '-', 'g') AS e

query re_extract
SELECT regexp_extract('abc123def', '[0-9]+') AS a, regexp_extract('abc', '[0-9]+') AS b, regexp_extract('key=val', '(\w+)=(\w+)', 2) AS c, regexp_extract('key=val', '(\w+)=(\w+)', 0) AS d

query re_columns
SELECT txt, regexp_matches(txt, '[äöüÄÖÜ]') AS a, regexp_replace(txt, '\s+', '_', 'g') AS b FROM str ORDER BY k

query re_column_pattern
SELECT s, regexp_matches('foobar', s) AS m FROM t WHERE s IS NOT NULL ORDER BY id

# ------------------------------------------------------- format / printf

query fmt_format
SELECT format('{}|{:5}|{:<5}|{:>5}|{:^5}|{:05}|{:x}|{:.2f}|{}|{}', 42, 42, 42, 42, 42, 42, 255, 3.14159, 'str', true) AS f

query fmt_format_misc
SELECT format('{0} {1} {0}', 'a', 'b') AS a, format('{:,}', 1234567) AS b, format('{}', NULL::INT) AS c, format('{{}}') AS d, format('{} and {}', 2.5, -3) AS e

query fmt_printf
SELECT printf('%d|%5d|%-5d|%05d|%x|%X|%o|%s|%%|%10.3f|%+d', 42, 42, 42, 42, 255, 255, 8, 'str', 3.14159, 5) AS p

query fmt_printf_null
SELECT printf('%s %s', NULL, 1) AS a, printf('%s-%d', s, x) AS b FROM t ORDER BY id

# --------------------------------------------------------------- misc

query misc_if
SELECT if(x > 15, 'big', 'small') AS a, if(b, 1, 0) AS c FROM t ORDER BY id

query misc_positional_order ordered
SELECT id, x FROM t ORDER BY #2 DESC NULLS LAST, #1

query misc_positional_from
SELECT #2 AS g, #1 + 1 AS i FROM t WHERE #3 > 15 ORDER BY 2

query misc_positional_join
SELECT a.id, b.x FROM t a JOIN t b ON a.id = b.id WHERE #9 > 40 ORDER BY 1

# A pattern x subject matrix: the regex engine against RE2.
query re_matrix
WITH p(i, pat) AS (VALUES (1, 'a+'), (2, '^a'), (3, 'b$'), (4, '(a|ab)(c|bcd)(d*)'), (5, 'a*?b'), (6, '\d{2,3}'), (7, '[[:alpha:]]+'), (8, '\bfoo\b'), (9, '(?i)HELLO'), (10, '[^a-c]+'), (11, 'x*'), (12, '(\w+)@(\w+)\.com'), (13, 'é+'), (14, '.'), (15, '(a)|(b)'), (16, 'a{2}'), (17, '[\s,]+'), (18, '(?:ab)+'), (19, '\Qa.b\E'), (20, '\pL+'), (21, 'a.c'), (22, '[a\-z]'), (23, '(?s:a.b)'), (24, '\Bo'), (25, '(a*)+b'), (26, 'colou?r'), (27, '[0-9]+(\.[0-9]+)?'), (28, '\x41'), (29, '[[:^digit:]]+'), (30, '\D\W\S')),
     s(j, txt) AS (VALUES (1, 'aaa'), (2, 'abcd'), (3, 'xyz'), (4, 'hello world'), (5, 'foo bar foobar'), (6, 'HeLLo'), (7, 'mail me: joe@example.com'), (8, 'a1b22c333'), (9, ''), (10, 'éé café'), (11, 'aab'), (12, 'a.b a,b'), (13, 'color colour'), (14, E'a\nb'), (15, '3.14 and 42'), (16, 'ABC'))
SELECT i, j, regexp_matches(txt, pat) AS m, regexp_full_match(txt, pat) AS f, regexp_extract(txt, pat) AS e, regexp_extract(txt, pat, 1) AS e1, regexp_replace(txt, pat, '<\0>', 'g') AS rg
FROM p, s ORDER BY i, j

query re_matrix_groups
WITH p(i, pat) AS (VALUES (1, 'a+'), (2, '^a'), (3, 'b$'), (4, '(a|ab)(c|bcd)(d*)'), (5, 'a*?b'), (6, '\d{2,3}'), (7, '[[:alpha:]]+'), (8, '\bfoo\b'), (9, '(?i)HELLO'), (10, '[^a-c]+'), (11, 'x*'), (12, '(\w+)@(\w+)\.com'), (13, 'é+'), (14, '.'), (15, '(a)|(b)'), (16, 'a{2}'), (17, '[\s,]+'), (18, '(?:ab)+'), (19, '\Qa.b\E'), (20, '\pL+'), (21, 'a.c'), (22, '[a\-z]'), (23, '(?s:a.b)'), (24, '\Bo'), (25, '(a*)+b'), (26, 'colou?r'), (27, '[0-9]+(\.[0-9]+)?'), (28, '\x41'), (29, '[[:^digit:]]+'), (30, '\D\W\S')),
     s(j, txt) AS (VALUES (1, 'aaa'), (2, 'abcd'), (3, 'xyz'), (4, 'hello world'), (5, 'foo bar foobar'), (6, 'HeLLo'), (7, 'mail me: joe@example.com'), (8, 'a1b22c333'), (9, ''), (10, 'éé café'), (11, 'aab'), (12, 'a.b a,b'), (13, 'color colour'), (14, E'a\nb'), (15, '3.14 and 42'), (16, 'ABC'))
SELECT i, j, regexp_replace(txt, pat, '[\1]') AS r1, regexp_replace(txt, pat, '\1\\', 'g') AS r2
FROM p, s WHERE i IN (4, 12, 15, 25, 27) ORDER BY i, j

query re_options
SELECT regexp_matches(E'a\nb', 'a.b') AS a, regexp_matches(E'a\nb', 'a.b', 's') AS b, regexp_matches('a.c', 'a.c', 'l') AS c, regexp_matches('abc', 'a.c', 'l') AS d, regexp_matches('ABC', 'abc', 'i') AS e, regexp_matches('ABC', 'abc', 'ic') AS f, regexp_replace('ÄÖÜ', 'ä', 'x', 'ig') AS g

query re_bad_pattern error
SELECT regexp_matches('a', '(')

query re_bad_option error
SELECT regexp_matches('a', 'a', 'q')
