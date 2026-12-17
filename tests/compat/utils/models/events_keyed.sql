select
    {{ dbt_utils.generate_surrogate_key(['user_id', 'event_id']) }} as event_key,
    {{ dbt_utils.star(from=ref('events'), except=['note']) }},
    {{ dbt_utils.safe_add(['amount', '1']) }} as amount_plus_one
from {{ ref('events') }}
