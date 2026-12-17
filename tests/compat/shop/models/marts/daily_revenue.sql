{{ config(materialized='incremental', unique_key='order_date') }}

select order_date, count(*) as orders, sum(revenue) as revenue
from {{ ref('orders') }}
{% if is_incremental() %}
-- Only the days since the last run (the last one again: it may have grown).
where order_date >= (select max(order_date) from {{ this }})
{% endif %}
group by order_date
