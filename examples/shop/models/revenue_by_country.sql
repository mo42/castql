SELECT country, COUNT(*) AS customers, SUM(revenue) AS revenue, AVG(revenue) AS avg_revenue
FROM customer_revenue
GROUP BY country
HAVING SUM(revenue) > 0
ORDER BY revenue DESC
