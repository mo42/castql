select id, order_id, {{ cents_to_amount('amount_cents') }} as amount,
    cast(paid_at as date) as day
from {{ source('finance_raw', 'payments') }}
