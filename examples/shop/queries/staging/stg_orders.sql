-- Only orders that count as revenue, with normalized columns.
SELECT
  order_id,
  customer_id,
  UPPER(sku) AS sku,
  quantity,
  ordered_at AS order_date
FROM orders
WHERE status = 'completed' AND quantity > 0
