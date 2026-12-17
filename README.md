# castql

castql compiles SQL queries into native programs and runs them as a
pipeline.

A project is a folder of queries that read files, databases and each
other's results. Each query becomes a small program that reads its inputs,
runs on all cores and writes its result to a file. Types are checked when a
query compiles, and only what changed is compiled again.

## Example
A project keeps input files in `seeds/` and queries in `queries/`, one per
file. A query reads seeds and other queries by name, and files by path:
```sql
-- queries/revenue.sql
SELECT c.country, sum(o.amount) AS revenue
FROM orders o JOIN customers c ON c.id = o.customer_id
GROUP BY ALL
```
```sh
cargo build --release      # needs Rust and a C++20 compiler (GCC or Clang)

castql run -p examples/shop                 # run every query
castql run -p examples/shop +top_customers  # one query and what it reads
castqlc emit -p examples/shop order_lines   # show the generated C++
```
Results are written to `target/out/`.

## What it does
- Reads CSV, Parquet, JSON, Excel, SQLite, DuckDB, PostgreSQL and MySQL.
- Queries can be Jinja templates, with macros and variables.
- Projects with a `dbt_project.yml` work too, including data tests,
  incremental models, snapshots and packages.
- `castqlc` compiles and `castql` runs, so a compiled project also runs on
  a machine without a compiler.

The SQL dialect follows [DuckDB](https://duckdb.org), and the project format
follows [dbt](https://www.getdbt.com)™. Neither is needed to build castql or
to run most projects. The [reference](docs/reference.md) has the details.

## Limitations
- Data must fit in memory.
- Compiling a query takes up to a few seconds, so castql is not meant for
  interactive use.
- There are no indexes or transactions: a table is a file.
- Not every feature of the dialect or the project format is supported.
- castql is young, and has been tested mainly on Linux.

## License
[MIT](LICENSE). Compiled queries contain castql's runtime; see
[Licenses](docs/reference.md#licenses) before distributing them.

castql is an independent project, not affiliated with the projects named
here. DuckDB is a trademark of the DuckDB Foundation. dbt is a trademark of
dbt Labs, LLC.
