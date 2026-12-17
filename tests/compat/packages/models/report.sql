-- The package's model, by name and with its package.
select d.day, d.total, d.currency, f.rate,
    {{ finance.cents_to_amount('d.total * 100 * f.rate') }} as converted
from {{ ref('finance', 'finance_daily') }} d
join {{ ref('fx_rates') }} f on f.currency = d.currency
