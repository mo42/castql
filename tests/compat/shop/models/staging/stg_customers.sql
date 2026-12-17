select
    id as customer_id,
    first_name || ' ' || last_name as customer_name,
    nullif(email, '') as email,
    coalesce(country, 'unknown') as country
from {{ ref('raw_customers') }}
