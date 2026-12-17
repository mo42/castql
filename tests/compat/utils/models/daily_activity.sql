select
    d.date_day,
    count(e.event_id) as events,
    {{ dbt.date_trunc('week', 'd.date_day') }} as week,
    {{ dbt.datediff("cast('2024-01-01' as date)", 'd.date_day', 'day') }} as day_number
from {{ ref('days') }} d
left join {{ ref('events') }} e on cast(e.happened_at as date) = d.date_day
group by all
