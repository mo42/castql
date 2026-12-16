select
    order_id,
    customer_id,
    cast(ordered_at as date) as order_date,
    status,
    quantity
from {{ source('raw', 'orders') }}
where quantity >= {{ var('min_quantity') }}
