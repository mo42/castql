select
    user_id,
    {{ dbt_utils.pivot('event', dbt_utils.get_column_values(ref('events'), 'event', order_by='event')) }}
from {{ ref('events') }}
{{ dbt_utils.group_by(1) }}
