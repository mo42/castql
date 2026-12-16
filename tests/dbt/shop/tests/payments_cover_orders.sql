-- Completed orders without a payment.
select o.order_id
from {{ ref('stg_orders') }} o
left join {{ ref('stg_payments') }} p using (order_id)
where o.status = 'completed' and p.order_id is null
