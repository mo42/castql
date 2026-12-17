select * from {{ ref('paid_orders') }} where paid <= 0
