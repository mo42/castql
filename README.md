# sqlc

`sqlc` compiles SQL queries into small native programs. Each query becomes
a C++ program that reads its inputs (CSV, Parquet, JSON, Excel, SQLite,
PostgreSQL, MySQL, …), runs the query on all cores and writes the result.
A project is a folder of queries that can read each other's results: `sqlc`
runs them in dependency order and recompiles only what changed. Types are
checked when a query compiles, before anything runs.

The SQL dialect is [DuckDB's](https://duckdb.org/docs/stable/sql/introduction),
and the conformance tests compare every result with DuckDB's (1096 of 1097
tests agree).

## Usage
```sh
cargo build --release      # needs a C++20 compiler (GCC or Clang)

sqlc run -p examples/shop                 # compile what changed, run every query
sqlc emit -p examples/shop order_lines    # show the generated C++
```
A project holds input files in `seeds/` and queries in `queries/*.sql`, one
per file, named by the file. A query reads seeds and other queries by name
(`FROM orders`), or files by path (`FROM 'data/events.parquet'`):
```sql
-- queries/revenue.sql
SELECT c.country, sum(o.amount) AS revenue
FROM orders o JOIN customers c ON c.id = o.customer_id
GROUP BY ALL
```
Results go to `target/out/`, and the programs in `target/bin/` also run on
their own. A query file may also write tables with `CREATE TABLE`, `INSERT`,
`UPDATE` and `DELETE`; a table is a file. See the
[reference](docs/reference.md) for details.

## Performance
Seconds per query over a 10M-row CSV file (420 MB), best of three runs, on
an 8-thread laptop (i5-1135G7), against DuckDB 2.0.1 running
`COPY (query) TO 'out.csv'` from Python. The comparison favors `sqlc`:
compiling a query (0.2–1 s) is not counted, and its programs know the
file's schema in advance, while DuckDB detects it on every run. One machine
and one data set, so take the numbers as a rough indication.

| Query | sqlc, 1 thread | sqlc, 8 threads | DuckDB, 1 thread | DuckDB, 8 threads |
|---|--:|--:|--:|--:|
| `count(*)` | 0.16 | 0.08 | 1.09 | 0.30 |
| filter, sum | 0.29 | 0.11 | 1.25 | 0.42 |
| filter, write 1M rows | 0.32 | 0.12 | 1.60 | 0.49 |
| `GROUP BY`, 1K groups | 0.58 | 0.18 | 1.49 | 0.51 |
| `GROUP BY` text, `count(DISTINCT)` | 0.59 | 0.18 | 1.53 | 0.46 |
| `count(DISTINCT)` per group | 0.47 | 0.14 | 1.12 | 0.36 |
| `GROUP BY`, 1M groups | 0.93 | 0.36 | 1.63 | 0.59 |
| `SELECT DISTINCT`, 2M rows | 0.94 | 0.35 | 1.36 | 0.48 |
| join, `GROUP BY` | 0.40 | 0.13 | 1.09 | 0.36 |
| join, 2.5M-row build side | 0.86 | 0.33 | 2.51 | 0.79 |
| `ORDER BY … LIMIT 10` | 0.35 | 0.11 | 1.12 | 0.37 |
| `ORDER BY`, write 10M rows | 1.25 | 0.50 | 4.05 | 1.26 |
| window, 1K partitions | 0.81 | 0.33 | 1.14 | 0.39 |
| window, 1 partition | 0.90 | 0.38 | 2.32 | 0.98 |

## Limitations
- No database: tables are files, and there are no views, indexes or
  transactions
- No spilling to disk: data must fit in memory
- Every query is compiled before it runs, so `sqlc` is not for interactive
  use
