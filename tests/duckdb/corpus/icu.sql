query icu_order
SELECT list(s ORDER BY s COLLATE en_us) AS l FROM (VALUES ('b'), ('a'), ('B'), ('A'), ('ä'), ('Z'), ('é'), ('e'), ('1'), ('_'), (' '), ('ab'), ('a b')) v(s)

query icu_order_sv
SELECT list(s ORDER BY s COLLATE sv) AS l FROM (VALUES ('b'), ('a'), ('ä'), ('z'), ('ö')) v(s)

query icu_order_de_ja
SELECT list(s ORDER BY s COLLATE de) AS d, list(s ORDER BY s COLLATE ja) AS j FROM (VALUES ('b'), ('a'), ('ä'), ('か'), ('あ'), ('カ')) v(s)

query icu_compare
SELECT 'a' COLLATE en_us = 'A' AS a, 'a' COLLATE en_us < 'B' AS b, 'ä' COLLATE en_us = 'a' AS c, 'a' COLLATE en_us = 'a' AS d, 'a' COLLATE EN_US < 'B' AS e

query icu_chained
SELECT 'a' COLLATE en_us.nocase = 'A' AS a, 'ä' COLLATE en_us.noaccent = 'a' AS b, 'Ä' COLLATE nocase.noaccent.de = 'a' AS c

query icu_distinct ordered
SELECT DISTINCT s COLLATE en_us AS s FROM (VALUES ('a'), ('A'), ('a'), ('b')) v(s) ORDER BY 1

query icu_minmax
SELECT max(s COLLATE en_us) AS hi, min(s COLLATE en_us) AS lo FROM (VALUES ('b'), ('a'), ('B'), ('ä')) v(s)

query icu_window ordered
SELECT s, row_number() OVER (ORDER BY s COLLATE de) AS r FROM (VALUES ('b'), ('a'), ('ä')) v(s) ORDER BY r

query icu_desc
SELECT list(s ORDER BY s COLLATE en_us DESC) AS l FROM (VALUES ('b'), ('a'), ('B'), ('ä')) v(s)

query icu_in_between
SELECT 'a' COLLATE en_us IN ('A', 'b') AS a, 'b' COLLATE en_us BETWEEN 'A' AND 'C' AS b

query icu_digits_ligature
SELECT list(s ORDER BY s COLLATE en_us) AS a, list(t ORDER BY t COLLATE en_us) AS b FROM (VALUES ('10', 'Æ'), ('9', 'ae'), ('a10', 'AE'), ('a9', 'af')) v(s, t)

query icu_group ordered
SELECT k, count(*) AS n FROM (SELECT s COLLATE en AS k FROM (VALUES ('x'), ('X'), ('x'), ('y')) v(s)) GROUP BY k ORDER BY k

query icu_order_by_column ordered
SELECT s FROM (VALUES ('b'), ('a'), ('B'), ('A'), ('ä')) v(s) ORDER BY s COLLATE en_us

query icu_unknown error
SELECT 'x' COLLATE xx_yy

query icu_de_de error
SELECT 'x' COLLATE de_de

query nocase_agg_order
SELECT list(s ORDER BY s COLLATE nocase) AS l, string_agg(s, ',' ORDER BY s COLLATE nocase DESC) AS g FROM (VALUES ('b'), ('A'), ('c'), ('B')) v(s)

query nfc_compare
SELECT 'e' || chr(769) COLLATE nfc = chr(233) AS a, 'e' || chr(769) = chr(233) AS b, 'a' COLLATE nfc.nocase = 'A' AS c, 'e' || chr(769) COLLATE nfc.noaccent = 'e' AS d

query nfc_order_group
SELECT list(s ORDER BY s COLLATE nfc) AS l, count(DISTINCT s COLLATE nfc) AS n, count(DISTINCT s) AS m FROM (VALUES ('b'), ('e' || chr(769)), (chr(233)), ('f'), ('A')) v(s)

query nfc_group
SELECT count(*) AS n FROM (VALUES ('e' || chr(769)), (chr(233))) v(s) GROUP BY s COLLATE nfc

query nfc_icu error
SELECT 'a' COLLATE en_us.nfc = 'a'

query icu_noaccent_compare
SELECT 'Ä' COLLATE icu_noaccent = 'A' AS a, 'ä' COLLATE icu_noaccent = 'a' AS b, 'a' COLLATE icu_noaccent = 'A' AS c, 'ß' COLLATE icu_noaccent = 'ss' AS d, 'Æ' COLLATE icu_noaccent = 'AE' AS e, 'a' COLLATE icu_noaccent.nocase = 'A' AS f

query icu_noaccent_order
SELECT list(s ORDER BY s COLLATE icu_noaccent) AS l FROM (VALUES ('b'), ('ä'), ('a'), ('A'), ('Z'), ('_')) v(s)

query icu_noaccent_distinct ordered
SELECT DISTINCT s COLLATE icu_noaccent AS s FROM (VALUES ('ä'), ('a'), ('A')) v(s) ORDER BY 1

query icu_noaccent_locale error
SELECT 'a' COLLATE en_us.icu_noaccent = 'a'
