select order_id, {{ cents_to_currency('amount_cents') }} as refunded
from {{ source('ledger', 'refunds') }}
