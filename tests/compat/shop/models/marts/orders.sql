{{ config(materialized='table') }}

{# One column per payment method, and the revenue after refunds. #}
{% set methods = ['card', 'paypal', 'voucher'] %}

select
    o.order_id,
    o.customer_id,
    o.order_date,
    o.status,
    {% for m in methods %}
    coalesce(p.{{ m }}, 0) as {{ m }}_amount,
    {% endfor %}
    coalesce(p.paid, 0) - coalesce(r.refunded, 0) as revenue
from {{ ref('stg_orders') }} o
left join (
    select
        order_id,
        {% for m in methods %}
        sum(amount) filter (where method = '{{ m }}') as {{ m }},
        {% endfor %}
        sum(amount) as paid
    from {{ ref('stg_payments') }}
    group by order_id
) p using (order_id)
left join {{ ref('stg_refunds') }} r using (order_id)
