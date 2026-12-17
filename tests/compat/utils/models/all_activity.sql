{{ dbt_utils.union_relations(relations=[ref('buys'), ref('views_only')]) }}
