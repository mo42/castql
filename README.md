# sqlc - Compile SQL to Native Binaries

`sqlc` compiles analytical SQL queries (DuckDB dialect) over CSV and Parquet
files into small, standalone native executables. Each query becomes a
statically typed C++ program that reads its inputs, runs that one query on all
cores and writes the result. No database engine is involved at runtime. Like
dbt without a warehouse, a project is a folder of queries that can read each
other's results; `sqlc` builds the dependency graph and only recompiles what
changed. The compiler checks types before anything runs, so a type error is
caught at compile time. `sqlc emit <query>` shows the generated source.

Results match DuckDB: 607 of the 608 queries in the conformance suite give
the same results as DuckDB itself, and the remaining one is unsupported.

## Benchmark
![Query runtime of sqlc vs DuckDB](docs/benchmark.svg)

Both systems read the same 10M-row CSV (420 MB, 6 columns) and write their
results as CSV. sqlc times are for the whole process and exclude compilation
(0.2–1 s per query, once). DuckDB times are for `COPY (query) TO 'out.csv'`
in the Python client. `sqlc` is faster on every query: 2.4–4.2× on scans,
filters, aggregations with few groups, joins (also with a 2.5M-row build
side), top-k, sorting and windows over one partition; 1.3–1.7× on `GROUP BY`
with 1M groups, `SELECT DISTINCT` and a window with 1K partitions.

## Installation and usage
```sh
git clone https://github.com/mo42/sqlc.git && cd sqlc
cargo build --release          # needs a C++20 compiler (GCC or Clang) at build time

sqlc run -p examples/shop      # compile what changed, run every query
sqlc emit -p examples/shop order_lines   # show the generated C++
```
A project holds `seeds/*.csv|parquet` (inputs) and `models/*.sql` (one
`SELECT` per file, named by its file name). Queries reference seeds, other
queries or file paths (`FROM 'data/events.parquet'`). Results go to
`target/out/`, and every binary in `target/bin/` also runs on its own. See
[docs/reference.md](docs/reference.md) for the project layout, types, the
full list of supported SQL, the architecture and testing.

## Missing compared to DuckDB
`sqlc` is an analytical engine: DDL and DML (`CREATE`, `INSERT`, `UPDATE`, …)
are out of scope. Not supported yet:

- Lists, structs and maps: `list()`, `array_agg`, `UNNEST`, `[1, 2]`
  literals, nested Parquet columns
- `TIME WITH TIME ZONE` (`current_time`), and `time_bucket` with a time
  zone argument
- Remote sources (`https://…`, `s3://…`), glob patterns
  (`'data/*.parquet'`), options of `read_csv` / `read_parquet`, and other
  formats (JSON, Excel, databases)
- ICU collations (`COLLATE en_us`); `NOCASE`, `NOACCENT` and `C` work
- Subqueries in a `FULL JOIN` condition, and in an outer join condition that
  read both sides
- Larger-than-memory data: there is no spilling to disk
- Interactive use: every query is compiled before it runs
