select id, name, tier, cast(updated_at as timestamp) as updated_at
from 'data/customers.csv'
