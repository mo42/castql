{{ config(materialized='ephemeral') }}
-- Payments per order, inlined wherever it is read.
select order_id, count(*) as payments, sum(amount) as paid
from {{ ref('stg_payments') }}
group by order_id
