select id, name, tier, dbt_valid_from as since
from {{ ref('customers_ts') }}
where dbt_valid_to is null
