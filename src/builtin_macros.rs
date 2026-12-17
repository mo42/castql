//! The macros every project can use without defining them: the generic
//! tests (`not_null`, `unique`, `accepted_values`, `relationships`) and
//! portable SQL helpers (`dateadd`, `type_string`, …), all in the `dbt`
//! macro namespace, where projects and packages expect them.
//!
//! Each helper is a small macro that dispatches
//! (`adapter.dispatch(name, 'dbt')`), so a project or package can replace
//! it; castql's own implementations (`duckdb__<name>`) write DuckDB SQL.

/// The helpers: name and parameters (with their defaults). Each becomes a
/// macro that dispatches to an implementation.
const HELPERS: &[(&str, &str)] = &[
    ("any_value", "expression"),
    ("bool_or", "expression"),
    ("cast_bool_to_text", "field"),
    ("concat", "fields"),
    ("hash", "field"),
    ("length", "expression"),
    ("position", "substring_text, string_text"),
    ("replace", "field, old_chars, new_chars"),
    ("right", "string_text, length_expression"),
    ("safe_cast", "field, type"),
    ("cast", "field, type"),
    ("split_part", "string_text, delimiter_text, part_number"),
    ("string_literal", "value"),
    ("escape_single_quotes", "expression"),
    ("except", ""),
    ("intersect", ""),
    ("dateadd", "datepart, interval, from_date_or_timestamp"),
    ("datediff", "first_date, second_date, datepart"),
    ("date_trunc", "datepart, date"),
    ("last_day", "date, datepart"),
    ("date", "year, month, day"),
    (
        "listagg",
        "measure, delimiter_text=\"','\", order_by_clause=none, limit_num=none",
    ),
    (
        "array_construct",
        "inputs=[], data_type=api.Column.translate_type('integer')",
    ),
    ("array_append", "array, new_element"),
    ("array_concat", "array_1, array_2"),
    ("equals", "expr1, expr2"),
    ("generate_series", "upper_bound"),
    ("get_powers_of_two", "upper_bound"),
    ("date_spine", "datepart, start_date, end_date"),
    ("current_timestamp", ""),
    ("current_timestamp_backcompat", ""),
    ("current_timestamp_in_utc_backcompat", ""),
    ("type_string", ""),
    ("type_timestamp", ""),
    ("type_float", ""),
    ("type_numeric", ""),
    ("type_bigint", ""),
    ("type_int", ""),
    ("type_boolean", ""),
];

/// castql's implementations, for DuckDB.
const IMPLEMENTATIONS: &str = r#"
{% macro duckdb__any_value(expression) %}arbitrary({{ expression }}){% endmacro %}
{% macro duckdb__bool_or(expression) %}bool_or({{ expression }}){% endmacro %}
{% macro duckdb__cast_bool_to_text(field) %}cast({{ field }} as {{ api.Column.translate_type('string') }}){% endmacro %}
{% macro duckdb__concat(fields) %}({{ fields | join(' || ') }}){% endmacro %}
{% macro duckdb__hash(field) %}md5(cast({{ field }} as {{ api.Column.translate_type('string') }})){% endmacro %}
{% macro duckdb__length(expression) %}length({{ expression }}){% endmacro %}
{% macro duckdb__position(substring_text, string_text) %}position({{ substring_text }} in {{ string_text }}){% endmacro %}
{% macro duckdb__replace(field, old_chars, new_chars) %}replace({{ field }}, {{ old_chars }}, {{ new_chars }}){% endmacro %}
{% macro duckdb__right(string_text, length_expression) %}right({{ string_text }}, {{ length_expression }}){% endmacro %}
{% macro duckdb__safe_cast(field, type) %}try_cast({{ field }} as {{ type }}){% endmacro %}
{% macro duckdb__cast(field, type) %}cast({{ field }} as {{ type }}){% endmacro %}
{# A list index: counts from the end when negative, null past either end. #}
{% macro duckdb__split_part(string_text, delimiter_text, part_number) %}string_split({{ string_text }}, {{ delimiter_text }})[{{ part_number }}]{% endmacro %}
{% macro duckdb__string_literal(value) %}'{{ value }}'{% endmacro %}
{% macro duckdb__escape_single_quotes(expression) %}{{ expression | replace("'", "''") }}{% endmacro %}
{% macro duckdb__except() %}except{% endmacro %}
{% macro duckdb__intersect() %}intersect{% endmacro %}
{# Whole units only: the count is truncated to an integer. #}
{% macro duckdb__dateadd(datepart, interval, from_date_or_timestamp) %}({{ from_date_or_timestamp }} + interval 1 {{ datepart }} * cast({{ interval }} as bigint)){% endmacro %}
{# The number of unit boundaries between the two. #}
{% macro duckdb__datediff(first_date, second_date, datepart) %}date_diff('{{ datepart }}', cast({{ first_date }} as timestamp), cast({{ second_date }} as timestamp)){% endmacro %}
{% macro duckdb__date_trunc(datepart, date) %}date_trunc('{{ datepart }}', {{ date }}){% endmacro %}
{% macro duckdb__last_day(date, datepart) %}cast(date_trunc('{{ datepart }}', {{ date }}) + interval 1 {{ datepart }} - interval 1 day as date){% endmacro %}
{% macro duckdb__date(year, month, day) %}make_date({{ year }}, {{ month }}, {{ day }}){% endmacro %}
{% macro duckdb__listagg(measure, delimiter_text, order_by_clause, limit_num) -%}
{%- if limit_num -%}
array_to_string(list_slice(list({{ measure }} {{ order_by_clause or '' }}), 1, {{ limit_num }}), {{ delimiter_text }})
{%- else -%}
string_agg({{ measure }}, {{ delimiter_text }} {{ order_by_clause or '' }})
{%- endif -%}
{%- endmacro %}
{% macro duckdb__array_construct(inputs, data_type) -%}
{%- if inputs -%}[{{ inputs | join(', ') }}]{%- else -%}cast([] as {{ data_type }}[]){%- endif -%}
{%- endmacro %}
{% macro duckdb__array_append(array, new_element) %}list_append({{ array }}, {{ new_element }}){% endmacro %}
{% macro duckdb__array_concat(array_1, array_2) %}list_concat({{ array_1 }}, {{ array_2 }}){% endmacro %}
{% macro duckdb__equals(expr1, expr2) %}({{ expr1 }} = {{ expr2 }}){% endmacro %}
{# Rows 1 to upper_bound, in column generated_number. #}
{% macro duckdb__generate_series(upper_bound) %}select range as generated_number from range(1, {{ upper_bound }} + 1){% endmacro %}
{# The smallest n with 2^n >= upper_bound. #}
{% macro duckdb__get_powers_of_two(upper_bound) -%}
{%- if upper_bound <= 0 -%}{{ exceptions.raise_compiler_error("upper bound must be positive") }}{%- endif -%}
{%- set n = namespace(power=0) -%}
{%- for _ in range(64) if 2 ** n.power < upper_bound -%}{%- set n.power = n.power + 1 -%}{%- endfor -%}
{{ return(n.power) }}
{%- endmacro %}
{# Every datepart from start_date up to (not including) end_date. #}
{% macro duckdb__date_spine(datepart, start_date, end_date) %}select range as date_{{ datepart }} from range(cast({{ start_date }} as timestamp), cast({{ end_date }} as timestamp), interval 1 {{ datepart }}){% endmacro %}
{% macro duckdb__current_timestamp() %}now(){% endmacro %}
{% macro duckdb__current_timestamp_backcompat() %}cast(current_timestamp as timestamp){% endmacro %}
{% macro duckdb__current_timestamp_in_utc_backcompat() %}cast(current_timestamp as timestamp){% endmacro %}
{% macro duckdb__type_string() %}{{ return(api.Column.translate_type('string')) }}{% endmacro %}
{% macro duckdb__type_timestamp() %}{{ return('TIMESTAMP') }}{% endmacro %}
{% macro duckdb__type_float() %}{{ return('DOUBLE') }}{% endmacro %}
{% macro duckdb__type_numeric() %}{{ return(api.Column.numeric_type('numeric', 28, 6)) }}{% endmacro %}
{% macro duckdb__type_bigint() %}{{ return('BIGINT') }}{% endmacro %}
{% macro duckdb__type_int() %}{{ return('INTEGER') }}{% endmacro %}
{% macro duckdb__type_boolean() %}{{ return('BOOLEAN') }}{% endmacro %}
"#;

/// The generic tests. Each selects the failing rows; the column names
/// (`unique_field`, `n_records`, `value_field`, `from_field`) are what a
/// test's `fail_calc` can refer to.
const TESTS: &str = r#"
{% test not_null(model, column_name) %}
select {{ column_name }} from {{ model }} where {{ column_name }} is null
{% endtest %}

{# One row per value found more than once. #}
{% test unique(model, column_name) %}
select unique_field, n_records
from (
    select {{ column_name }} as unique_field, count(*) as n_records
    from {{ model }}
    group by {{ column_name }}
) as per_value
where n_records > 1 and unique_field is not null
{% endtest %}

{# One row per value outside the list (nulls pass). #}
{% test accepted_values(model, column_name, values, quote=True) %}
{%- set listed = [] -%}
{%- for v in values -%}
{%- do listed.append("'" ~ v ~ "'" if quote else v) -%}
{%- endfor -%}
select {{ column_name }} as value_field, count(*) as n_records
from {{ model }}
where {{ column_name }} not in ({{ listed | join(', ') }})
group by {{ column_name }}
{% endtest %}

{# The rows whose (non-null) value is missing from `field` of `to`. #}
{% test relationships(model, column_name, to, field) %}
select from_field
from (
    select {{ column_name }} as from_field
    from {{ model }}
    where {{ column_name }} is not null
) as child_rows
where from_field not in (
    select {{ field }} from {{ to }} where {{ field }} is not null
)
{% endtest %}
"#;

/// The macro source: the tests, the dispatching helpers and their
/// implementations.
pub fn source() -> String {
    let mut out = String::from(TESTS);
    for (name, params) in HELPERS {
        let args: Vec<&str> = split_params(params)
            .into_iter()
            .map(|p| p.split('=').next().unwrap_or("").trim())
            .filter(|p| !p.is_empty())
            .collect();
        out.push_str(&format!(
            "{{% macro {name}({params}) %}}{{{{ return(adapter.dispatch('{name}', 'dbt')({})) }}}}{{% endmacro %}}\n",
            args.join(", ")
        ));
    }
    out.push_str(IMPLEMENTATIONS);
    out
}

/// Parameters, split at the commas outside quotes and brackets.
fn split_params(params: &str) -> Vec<&str> {
    let (mut out, mut start, mut depth, mut quote) = (vec![], 0, 0i32, None);
    for (i, c) in params.char_indices() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(c),
            (None, '(' | '[' | '{') => depth += 1,
            (None, ')' | ']' | '}') => depth -= 1,
            (None, ',') if depth == 0 => {
                out.push(&params[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&params[start..]);
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_helper_has_an_implementation() {
        for (name, _) in super::HELPERS {
            assert!(
                super::IMPLEMENTATIONS.contains(&format!("macro duckdb__{name}(")),
                "{name}"
            );
        }
        assert_eq!(
            super::split_params("a, d=\"','\", f=g(1, 2)"),
            ["a", " d=\"','\"", " f=g(1, 2)"]
        );
    }
}
