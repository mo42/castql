-- Revenue per customer, including customers without orders.
WITH per_customer AS (
  SELECT customer_id, COUNT(*) AS orders, SUM(amount) AS revenue
  FROM order_lines
  GROUP BY customer_id
)
SELECT
  c.id AS customer_id,
  c.name,
  COALESCE(c.country, 'unknown') AS country,
  COALESCE(pc.orders, 0) AS orders,
  COALESCE(pc.revenue, 0.0) AS revenue,
  CASE
    WHEN pc.revenue >= 100 THEN 'gold'
    WHEN pc.revenue > 0 THEN 'silver'
    ELSE 'none'
  END AS tier
FROM customers c
LEFT JOIN per_customer pc ON pc.customer_id = c.id
ORDER BY revenue DESC, customer_id
