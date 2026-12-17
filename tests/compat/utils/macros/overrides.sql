{% macro default__safe_add(field_list) -%}
    {%- set fields = [] -%}
    {%- for field in field_list -%}
        {%- do fields.append("coalesce(" ~ field ~ ", 0)") -%}
    {%- endfor -%}
    ({{ fields | join(' + ') }})
{%- endmacro %}
