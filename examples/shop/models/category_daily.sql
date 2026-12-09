SELECT order_date, category, SUM(quantity) AS units, MAX(amount) AS biggest_line
FROM order_lines
GROUP BY order_date, category
ORDER BY order_date, category
