select day, sum(amount) as total, {{ currency_label() }} as currency, count(*) as payments
from {{ ref('stg_payments') }}
group by all
