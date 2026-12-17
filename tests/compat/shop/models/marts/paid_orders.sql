{{ config(materialized='external', location='target/paid_orders.csv') }}

select o.order_id, o.customer_id, p.payments, p.paid
from {{ ref('stg_orders') }} o
join {{ ref('stg_paid_orders') }} p using (order_id)
