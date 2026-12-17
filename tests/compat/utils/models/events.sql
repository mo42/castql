-- One row per event: the duplicate is dropped.
{{ dbt_utils.deduplicate(relation=ref('stg_events'), partition_by='event_id', order_by='happened_at desc') }}
