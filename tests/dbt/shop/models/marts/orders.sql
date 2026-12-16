{{ config(materialized='table') }}

{% set methods = ['card', 'paypal', 'voucher'] %}

with payments as (
    select
        order_id,
        {% for m in methods -%}
        sum(case when method = '{{ m }}' then amount else 0 end) as {{ m }}_amount,
        {% endfor -%}
        sum(amount) as paid
    from {{ ref('stg_payments') }}
    group by order_id
)

select
    o.order_id,
    o.customer_id,
    o.order_date,
    o.status,
    {% for m in methods -%}
    coalesce(p.{{ m }}_amount, 0) as {{ m }}_amount,
    {% endfor -%}
    coalesce(p.paid, 0) - coalesce(r.refunded, 0) as revenue
from {{ ref('stg_orders') }} o
left join payments p using (order_id)
left join {{ ref('stg_refunds') }} r using (order_id)
