select event_id, user_id, amount from {{ ref('events') }} where event = 'buy'
