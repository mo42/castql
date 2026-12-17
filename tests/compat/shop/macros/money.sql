{# Amounts are stored in cents. #}
{% macro cents_to_currency(column, scale=2) -%}
    round({{ column }} / 100.0, {{ scale }})
{%- endmacro %}

{% macro star_except(relation, except=[]) -%}
    {%- if not execute -%}{{ return('*') }}{%- endif -%}
    {%- set cols = [] -%}
    {%- for col in adapter.get_columns_in_relation(relation) -%}
        {%- if col.name | lower not in except | map('lower') | list -%}
            {%- do cols.append(adapter.quote(col.name)) -%}
        {%- endif -%}
    {%- endfor -%}
    {{ return(cols | join(', ')) }}
{%- endmacro %}
