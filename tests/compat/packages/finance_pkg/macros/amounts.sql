{% macro cents_to_amount(col) %}({{ col }}) / 100.0{% endmacro %}

{% macro currency_label() %}'{{ var("currency") }}'{% endmacro %}
