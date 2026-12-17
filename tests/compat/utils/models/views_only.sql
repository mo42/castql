select event_id, user_id, event from {{ ref('events') }} where event = 'view'
