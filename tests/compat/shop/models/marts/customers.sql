select
    {{ star_except(ref('stg_customers'), ['email']) }},
    count(o.order_id) as orders,
    coalesce(sum(o.revenue), 0) as revenue,
    '{{ var("currency") }}' as currency
from {{ ref('stg_customers') }} c
left join {{ ref('orders') }} o using (customer_id)
group by all
