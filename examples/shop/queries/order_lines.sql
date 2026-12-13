-- Orders enriched with product data (inner join drops unknown SKUs).
SELECT
  o.order_id,
  o.customer_id,
  o.order_date,
  p.title,
  p.category,
  o.quantity,
  ROUND(o.quantity * p.unit_price, 2) AS amount
FROM stg_orders o
JOIN products p ON p.sku = o.sku
