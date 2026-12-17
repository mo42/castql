{% macro default__safe_add(field_list) -%}
(0 {%- for f in field_list %} + coalesce({{ f }}, 0) {%- endfor %})
{%- endmacro %}
