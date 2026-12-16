{{ config(materialized='view') }}
-- depends_on: {{ ref('customers') }}
select customer_name, revenue
from {{ ref('customers') }}
where revenue > {{ var('top_threshold', 20) }}
