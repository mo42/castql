# castql reference

Details behind the [README](../README.md). The SQL itself is DuckDB's: for
syntax, functions and file options, see the
[DuckDB documentation](https://duckdb.org/docs/stable/sql/introduction).
This page covers what is specific to `castql`.

## Projects
```text
my_project/
  seeds/          input files, read by name: FROM customers
  queries/        one .sql file per query (subfolders allowed), read by name
  target/         generated: build/*.cpp, bin/*, out/*.csv|parquet, caches
```
Without a `queries/` folder, the `*.sql` files in the project root are the
queries. A query reads seeds and other queries by name, and files by path,
relative to the project root:
```sql
SELECT o.*, c.country
FROM orders o                                -- a seed or another query
JOIN 'data/customers.parquet' c ON c.id = o.customer_id
WHERE o.day >= '2024-01-01'
```
`castql` finds these references, orders the queries by them and rejects
cycles (`dependency cycle detected: a -> b -> a`).

```sh
castql run   -p examples/shop                     # compile what changed, run everything
castql run   -p examples/shop customer_revenue    # just this query
castql run   -p examples/shop +customer_revenue   # this query and what it reads
castql run   -p examples/shop order_lines+        # this query and what reads it
castql run   -p examples/shop --exclude top_customers
castql ls    -p examples/shop +top_customers      # what would run, in order
castqlc compile -p examples/shop                  # compile only
castqlc graph -p examples/shop                    # order, dependencies, schemas
castqlc emit  -p examples/shop order_lines        # the generated C++
castqlc explain -p examples/shop order_lines      # the optimized plan
castqlc render -p examples/shop order_lines       # the SQL, its Jinja rendered
castqlc clean -p examples/shop
```
`castqlc` compiles the whole project and writes `target/castql_manifest.json`: each
query's program, its output file, its dependencies and its schema, or the
error it failed with. `castql` runs the programs from the manifest. Before
that, it calls `castqlc compile` when `castqlc` is installed (next to
`castql`, on `PATH`, or as `$CASTQLC`) and `--no-compile` is not given. It
passes the commands `compile`, `graph`, `emit`, `explain` and `clean` on to
`castqlc`.

Selection uses node selectors:
- a query's name, a folder (`staging`, `shop.staging`) or a path
  (`models/staging`), with `*` and `?` wildcards
- the methods `tag:`, `path:`, `file:`, `fqn:`, `package:`,
  `config.<key>:` and `source:x+` (the queries reading source `x` and
  what is downstream of them)
- the graph operators `+x`, `x+`, `2+x+1` and `@x`
- unions (`a b`) and intersections (`a,b`), and `--exclude`

A query that is not selected does not run, and the queries reading it use
its output from an earlier run. If that output is missing, `castql` stops
before running anything.
```text
$ castql run -p examples/shop
[1/6] OK    stg_orders                            8 rows       1 ms
[2/6] OK    order_lines                           7 rows       1 ms
...
Done. OK=6 ERROR=0 SKIP=0
```
- Queries compile in parallel, and a query is recompiled only when its
  generated C++ changes (its SQL, or the schema of something it reads).
- Independent queries run at the same time and share the cores. A query
  that fails is reported as `ERROR`, the queries after it as `SKIP`; the
  others still run.
- A query that other queries read is written as Parquet
  (`target/out/<query>.parquet`); the others as CSV.
- Each program in `target/bin/` runs on its own: `target/bin/<query>
  [OUTPUT]` writes CSV, or Parquet if the name ends in `.parquet`, or to
  stdout. Paths are relative to the working directory.

### Building
A C++20 compiler is needed: `c++` by default, else `CXX` or `--cxx`. GCC
and Clang both work; Clang compiles faster, and GCC's programs ran up to
20% faster in our tests. Programs are built for the local CPU
(`--portable` turns that off) and linked statically when the static C and
C++ libraries are installed (`glibc-static`, `libstdc++-static`), which
saves about 1 ms per start; `--dynamic` turns that off.

## Jinja
Query files are Jinja templates. Macros are the
`{% macro %}` blocks in `macros/**/*.sql`, and they can be called from any
query and from each other:
```sql
-- macros/money.sql
{% macro money(col) %}round({{ col }}, 2){% endmacro %}

-- queries/report.sql
{{ config(materialized='table') }}
SELECT id, {{ money('amount') }} AS amount
FROM {{ ref('orders') }}
WHERE day >= '{{ var("start", "2024-01-01") }}'
```
- `ref('x')` names a query or seed and makes it a dependency. A bare
  table name (`FROM orders`) also still works.
- `var('x', default)` takes its values from `--vars '{"x": …}'` (JSON).
- `config(...)` values are recorded in the manifest.
- These work as templates expect: `env_var`, `this`, `target`, `execute`, `log`,
  `exceptions.raise_compiler_error`, `return()` in macros, `{% test %}`
  blocks (as `test_<name>` macros), `tojson`, `fromjson`, `zip`, `set`,
  and the Python string and dict methods.
- `adapter.get_columns_in_relation(ref('x'))` returns the columns of
  query `x`, as `Column` objects (`is_string()`, `data_type`, …).
- Portable SQL helpers are built in, in the `dbt` namespace that
  templates call them by: `dbt.dateadd`, `dbt.datediff`,
  `dbt.date_trunc`, `dbt.last_day`, `dbt.date_spine`, `dbt.concat`,
  `dbt.hash`, `dbt.safe_cast`, `dbt.split_part`, `dbt.listagg`,
  `dbt.type_string` (and the other `type_*`), `dbt.any_value`,
  `dbt.bool_or`, the array helpers and more (`src/builtin_macros.rs`).
  Each dispatches, so a project or package can replace it.
  `adapter.dispatch` finds `duckdb__`/`default__` implementations,
  following the project's `dispatch:` search order.
- **Queries at compile time**: `run_query`, `{% call statement(…) %}`
  with `load_result`, `load_relation`, `adapter.get_relation` and
  `adapter.load_relation` run in DuckDB (libduckdb) when castqlc
  compiles. That database has the target's DuckDB files attached
  (read-only), the seeds, the outputs of earlier runs, and the inlined
  views and ephemeral models, each under its own name.
  - A query whose template queries a model that has not been built yet is
    *deferred*: `castqlc` reports `DEFER`, and `castql` compiles it when
    it runs, after what it reads (this needs `castqlc` next to `castql`).
  - A query whose template ran queries is compiled again when it runs, so
    it sees the data of that run. `castql --no-compile` runs what was
    compiled before instead.

A template is rendered twice. When the project loads, it is
rendered with `execute` false to find its `ref()`s and `config()`. If the
result is not valid SQL (for example, because column lists are still
empty), its `ref()`s alone are its dependencies. When it compiles, it is
rendered again with `execute` true, in dependency order and with the
schemas of the queries it reads. That result is the SQL that gets
compiled. It is written to `target/compiled/`, and `castqlc render
QUERY` prints it. A `ref()` reached only during that second rendering
must also appear where parsing sees it, for example as
`-- depends_on: {{ ref('x') }}`. SQL that only looks like Jinja (such as
`format('{{}}')`) goes in a `{% raw %}` block.

## Projects with a project file
A folder with a `dbt_project.yml` is read in that project format, and
castql's goal is that existing DuckDB projects in it run unchanged:
- **`dbt_project.yml`**: castql reads `name`, `profile`, `model-paths`,
  `seed-paths`, `macro-paths`, `test-paths`, `snapshot-paths`,
  `packages-install-path`, `dispatch` and `vars` (global and scoped to the
  project). It also reads the `models:`, `snapshots:` and `data_tests:`
  config trees: `+key` configs per folder and per model, where deeper
  levels win, `tags` add up and `meta` merges.
- **Packages** are read from `dbt_packages/` (or
  `packages-install-path`), where the usual package installer puts them;
  castql does not download them. A `local:` package in `packages.yml` is
  read from its folder when it is not installed.
  - Their macros and generic tests are available in their namespaces
    (`my_package.star(…)`), and dispatch follows the project's
    `dispatch:` config, so a project can override a package's
    implementation. An unqualified call in a package's macro finds that
    package's macros first, then the root project's, then the builtin
    ones.
  - Their models, seeds, snapshots, sources and tests are built with the
    project's. A package's configs come from its own project file, with
    the root project's config tree for that package (`models:
    my_package: …`) applied over them; its `var()`s see its own vars,
    then the root's global vars, then the root's vars scoped to the
    package, then `--vars`.
  - `ref('my_package', 'x')` names a package's model; model names must be
    unique across packages. Selection by `package:my_package` works.
    Unique ids carry the package (`model.my_package.x`).
- **YAML files next to the models**:
  - `sources:` follow the DuckDB conventions. A source with an
    `external_location` (in `meta:` or `config:`, formatted with `{name}`
    and `{identifier}`) reads that file, or that table function, such as
    `read_csv(...)`. Any other source is a table in the target's DuckDB
    file, or in a database from its `attach:` list, read through libduckdb.
  - `models:` entries give `config` and `tags`.
- **`profiles.yml`** (from `--profiles-dir`, `$DBT_PROFILES_DIR`, the
  project or `~/.dbt`): the profile's target, or `--target`, gives
  `target` in templates and the databases of sources. Without a profile,
  the target is an in-memory DuckDB database named `dev`.
- **Rendering**: all YAML files are rendered with `env_var()` and `var()`
  first.
- **Models**: `enabled: false` leaves a model out. How a model is
  written follows its `materialized` config (see below).
- **Output**: compiled SQL goes to `target/compiled/<package>/…`.
  castql's own manifest is `target/castql_manifest.json`. castqlc also
  writes `target/manifest.json` (manifest schema v12), for the tools that
  read it: lineage (`parent_map`, `child_map`), nodes
  with their configs, raw and compiled code, columns (with castql's
  types), tests with their arguments, seeds and sources. Unique ids are
  castql's, as in `run_results.json`: a generic test's has no hash
  suffix.

```sh
castql run --project-dir my_project --target dev -s "tag:daily+" --vars '{start: 2024-01-01}'
```

### Materializations
The default is `view`. Queries in projects without a project file
default to `table`.

| `materialized` | What castql does |
|---|---|
| `table` | Writes `target/out/<name>.parquet` if other queries read it, else `.csv` |
| `view` | Inlined into the models that read it: compiled into their programs, so it has no program or file of its own. A view that no model reads is written like a table |
| `ephemeral` | Always inlined, never written |
| `incremental` | See below |
| `external` | Writes its `location` (by default `<external_root>/<name>.<format>`), as `format` `parquet` (the default) or `csv`; readers read that file |
| `snapshot` | See Snapshots below |

- **Inlining** fuses a view into each reader, so the optimizer works on
  the whole query. It also means that `castql run -s stg_orders` does
  nothing visible for an inlined view.
- **Incremental models** get two programs, both in the manifest:
  - The first run, and any run with `--full-refresh`, runs the model as
    written (`is_incremental()` is false).
  - Later runs render it with `is_incremental()` true and `{{ this }}`
    naming the previous output. The new rows are then merged as
    `incremental_strategy` says: `delete+insert` (the default,
    keyed by `unique_key`, honouring `incremental_predicates`), `append`,
    or `merge` (with a `unique_key`, replacing whole rows).
  - Both runs must give the same columns and types. A model whose columns
    change needs `--full-refresh`.
- **Publishing**: when the profile's target has a database file (`path`),
  each run copies the results of the models it ran into that database,
  as tables, and as views over external files.
  - This needs libduckdb (see Inputs).
  - `--no-publish` skips it.
  - Inlined views are not published.

```sh
castql build                    # incremental models build on their last output
castql build --full-refresh     # rebuild them from scratch
```

### Snapshots
Snapshots record how rows change over time (type 2 slowly changing
dimensions):
- **Where**: `{% snapshot name %}…{% endsnapshot %}` blocks in the
  snapshot paths, and `snapshots:` entries with a `relation:`
  (`ref('x')` or `source('s', 't')`) in the YAML files.
- **Configs**: `unique_key` (a column or a list), `strategy` `timestamp`
  (with `updated_at`) or `check` (with `check_cols`, `all` or a list),
  `hard_deletes` (`ignore`, `invalidate`, `new_record`; or the older
  `invalidate_hard_deletes`), `dbt_valid_to_current` and
  `snapshot_meta_column_names`.
- **Columns**: the query's, then `dbt_scd_id`, `dbt_updated_at`,
  `dbt_valid_from`, `dbt_valid_to` (and `dbt_is_deleted` with
  `new_record`), with the values tools reading snapshots expect.
- **Runs**: a snapshot is built like an incremental model, with two
  programs. The first run selects the current rows. Later runs close the
  versions that changed or were deleted (`dbt_valid_to`) and add the new
  ones. `--full-refresh` does not rebuild snapshots.
- **Commands**: `castql snapshot` runs the snapshots, `castql build` runs
  them with the models, and `castql run` leaves them out.
  `resource_type:snapshot` selects them.
- They are written to `target/out/<name>.parquet` and published to the
  target's schema (a legacy `target_schema` is ignored).

## Data tests
A data test is a query that returns the failing rows, and it
is compiled into a program like a model.
- **Generic tests** are declared under `tests:` (or `data_tests:`) of
  models, columns and source tables in the YAML files.
  - `unique`, `not_null`, `accepted_values` and `relationships` are built
    in.
  - More tests are `{% test name(model, column_name, …) %}` blocks in the
    macros or in `tests/generic/`. A project may also replace the built-in
    ones this way.
  - Tests get names from the test, the target and the arguments
    (`not_null_orders_order_id`).
- **Singular tests** are the `.sql` files in `tests/` (the
  `test-paths`).
- **Configs**: `severity`, `warn_if`, `error_if`, `where`, `limit`,
  `fail_calc`, `enabled` and `tags`, set on the test, in `config:`, or for
  folders under `data_tests:` in `dbt_project.yml`.
- **Failing rows** are written to `target/out/tests/<test>.csv`.

```sh
castql test  -s orders        # the tests of orders
castql build                  # models and tests, in dependency order
castql ls -s "test_type:singular resource_type:test"
```
- **Selection**: selecting a model also selects its tests ("eager"
  indirect selection), and `--exclude` removes them again. Tests can also
  be selected with `test_name:`, `test_type:generic|singular` and
  `resource_type:test`.
- **What runs**: `castql run` runs models only, `castql test` tests only,
  and `castql build` both.
- **Failures**: in `build`, a test that fails with severity `error` skips
  what is downstream of the models it tests. A warning does not.
- **Results** are written to `target/run_results.json` (run results
  schema v6).
  Test statuses are `pass`, `warn` and `fail`, with a failure count.

## Scripts: tables as files
A query file may also write tables, with
[`CREATE TABLE`](https://duckdb.org/docs/stable/sql/statements/create_table),
[`INSERT`](https://duckdb.org/docs/stable/sql/statements/insert),
[`UPDATE`](https://duckdb.org/docs/stable/sql/statements/update),
[`DELETE`](https://duckdb.org/docs/stable/sql/statements/delete),
`TRUNCATE` and `DROP TABLE`. The statements run in order, and an optional
final `SELECT` is the file's result. There is no database: a table is a
file. A name is `target/out/<name>.parquet`; a quoted path is that file, CSV
or Parquet by its extension.
```sql
CREATE TABLE items AS SELECT * FROM 'raw/items.csv';
INSERT INTO items VALUES (4, 'kiwi', 0.5);
UPDATE items SET price = price * 2 WHERE name LIKE 'p%';
DELETE FROM items USING discontinued d WHERE d.id = items.id;
CREATE OR REPLACE TABLE 'data/log.csv' (at TIMESTAMP NOT NULL, msg VARCHAR DEFAULT 'none');
INSERT INTO 'data/log.csv' (at) VALUES (now());
SELECT count(*) FROM items
```
- `CREATE TABLE` fails if the table exists, so a script that creates one
  runs again only with `CREATE OR REPLACE` (or `IF NOT EXISTS`, or after
  `DROP TABLE IF EXISTS`). A file that exists already can be changed
  directly: its columns are read when the script compiles.
- `NOT NULL` is checked by every statement. Parquet tables keep it (as
  REQUIRED columns), CSV tables don't. `DEFAULT` holds within the script
  that creates the table. Other constraints, `ON CONFLICT` and `RETURNING`
  are not supported.
- One query file writes a given table; files reading it run after it.
- A script changes no table unless it succeeds: each statement writes a
  hidden staging file next to its table, and the files move into place at
  the end. Every statement rewrites its whole table, so an `INSERT` costs as
  much as reading and writing the file.
- Without a final `SELECT`, `castql run` shows the rows the last statement
  affected.

## Inputs
What can be read, with links to DuckDB's documentation of the options:

| Source | Example | Notes |
|---|---|---|
| [CSV](https://duckdb.org/docs/stable/data/csv/overview) | `'data/x.csv'`, `read_csv('x.tsv', delim='\t')` | delimiter detected if not given |
| [Parquet](https://duckdb.org/docs/stable/data/parquet/overview) | `'data/x.parquet'` | all standard encodings and codecs |
| [JSON](https://duckdb.org/docs/stable/data/json/overview) | `read_json('x.json', format='array')` | also `.jsonl`, `.ndjson` |
| [Excel](https://duckdb.org/docs/stable/core_extensions/excel) | `read_xlsx('book.xlsx', sheet='Q1')` | |
| [Several files](https://duckdb.org/docs/stable/data/multiple_files/overview) | `'logs/**/*.parquet'`, `read_csv(['a.csv', 'b.csv'])` | `union_by_name`, `filename` |
| [Hive partitions](https://duckdb.org/docs/stable/data/partitioning/hive_partitioning) | `'data/year=*/*.parquet'` | conditions on keys skip files |
| Compressed | `'x.csv.gz'`, `'x.json.zst'` | via the system's zlib / libzstd |
| Remote | `'https://…/x.csv'`, `'s3://bucket/*.parquet'` | via `curl`; S3 signed with `AWS_*` variables |
| [SQLite](https://duckdb.org/docs/stable/core_extensions/sqlite) | `sqlite_scan('x.db', 't')`, `ATTACH 'x.db' (TYPE sqlite)` | via libsqlite3 |
| [PostgreSQL](https://duckdb.org/docs/stable/core_extensions/postgres) | `ATTACH 'dbname=shop' AS pg (TYPE postgres)` | via libpq; also `postgres_query` |
| [MySQL / MariaDB](https://duckdb.org/docs/stable/core_extensions/mysql) | `ATTACH 'host=… database=shop' AS my (TYPE mysql)` | via libmariadb; also `mysql_query` |
| DuckDB files | `ATTACH 'shop.duckdb' AS d` | via libduckdb |

The schema of every input is fixed when the query compiles: from the file
(or, for databases, the server) as it is then. The program reads the data
each time it runs, and expands glob patterns again, so new files are picked
up as long as their columns fit.
- CSV types are inferred from all values and cached in `target/schemas/`. A
  header cell can set a type, for columns without values or for exact
  decimals: `amount:<double>`, `"price:<decimal(10,2)>"`.
- `ATTACH` statements come first in a query file. Programs fetch only the
  columns they use. Connection strings are compiled into the program, so
  keep passwords in `PGPASSWORD`, `~/.pgpass` and the like.
- Libraries for databases, ICU collations and some Parquet codecs are
  loaded when a program needs them. Programs that read DuckDB files (or call
  `json_serialize_sql`) link dynamically; `CASTQL_LIBDUCKDB` names the library
  if it is not found.

## Types
Every column has a static type, checked when the query compiles:
```text
error: queries/bad.sql: in SELECT `a + b`: type error: operator + needs numeric operands (got BIGINT NOT NULL, VARCHAR NOT NULL)
```
The types are [DuckDB's](https://duckdb.org/docs/stable/sql/data_types/overview):
integers of all widths (signed and unsigned, up to `HUGEINT`), `DOUBLE`,
`DECIMAL(w,s)`, `VARCHAR`, `BOOLEAN`, `DATE`, `TIME`, `TIMESTAMP`,
`TIMESTAMPTZ`, `TIMETZ`, `INTERVAL`, `BLOB`, `ENUM`, `JSON`, and nested
lists, structs and maps. Values print the same way (`100.0`, `[1, NULL]`,
`{'a': 1}`), and CSV output holds nested values as one quoted field.

The compiler also tracks which columns can be NULL. A string literal
compared with a typed column is cast while compiling, so a mistyped
`WHERE day >= '2024-13-01'` is a compile error.

Times with zones use the `TZ` environment variable of the running program,
else `/etc/localtime`.

## SQL
`castql` handles queries (`SELECT`, `WITH [RECURSIVE]`, `VALUES`, set
operations) and the script statements above. That includes all joins but
`ASOF` and `POSITIONAL` (`LATERAL`, `SEMI` and `ANTI` work), correlated subqueries,
`GROUP BY` with `GROUPING SETS` / `ROLLUP` / `CUBE`, window functions with
all frame types, `QUALIFY`, star expressions (`* EXCLUDE (…)`,
`COLUMNS('re')`), lambdas and list comprehensions, and
[collations](https://duckdb.org/docs/stable/sql/expressions/collations)
(`NOCASE`, `NOACCENT`, `NFC` and ICU locales such as `de`).

Most [functions](https://duckdb.org/docs/stable/sql/functions/overview)
work: text, regular expressions, math, dates and times, lists, structs,
maps, JSON, BLOBs and enums, and some 40 aggregates (with `DISTINCT`,
`FILTER` and `ORDER BY`). To see what a query uses that `castql` lacks, run
`castql build`: unsupported SQL is a compile error that names it.

## How queries run
A program uses all cores. Each thread reads a contiguous part of the input
(CSV byte ranges, Parquet row groups) through the query's pipeline into its
own state, and the states are merged in file order. So the result is the
same on any number of threads, down to the row order (only the last digits
of floating-point sums can differ). `CASTQL_THREADS=n` sets the number of
threads.

- Hash tables use open addressing and keep groups in the order first
  seen. With many groups, threads partition their rows by hash and the
  partitions are aggregated in parallel.
- Sorts are parallel radix sorts, directly on the rows when they are small
  and of fixed size.
- The compiler knows the order of a query's output from its `ORDER BY`. A
  later sort or window that needs that order is skipped (`castql explain`
  shows `sort skipped`); the program still checks the order and fails if
  the input file was changed.

## Deploying compiled programs
A compiled `target/` folder runs where no compiler is installed (`castql
run --no-compile`), and it may run against other data and other databases
than the ones it was compiled with.
- **Secrets stay out of programs.** Any part of a PostgreSQL or MySQL
  connection string that came from `env_var()` (in a query or in
  `profiles.yml`) is read from the environment when the program runs:
  - The program gets `${NAME}`, not the value, so the same program
    connects to whichever database the environment names.
  - If the variable is not set, the program fails with an error that
    names it.
  - S3 credentials (`AWS_ACCESS_KEY_ID`, …) are read at run time anyway.
  - A password written literally into the SQL is compiled in: use
    `env_var()` for it.
- **Secrets stay out of `target/`.** The compiled SQL in
  `target/compiled/` and the errors castqlc prints show the values of
  secret variables as `${NAME}`. Secret variables are
  `DBT_ENV_SECRET_…`, or names containing PASSWORD, SECRET, TOKEN,
  API_KEY, PRIVATE_KEY or PWD, or ending in `_PW` or `_PASS`. The plan in
  the generated C++ shows every `env_var()` value that way.
- **Inputs are checked when a program opens them.** The types inferred
  when compiling are compiled in, so a program checks that its inputs
  still match:
  - CSV columns are found by name, and a value that does not parse as
    the column's type is an error.
  - Parquet columns (including DuckDB tables, which are read as Parquet)
    must still have a compatible type. For example, a column that became
    text, or a 32-bit integer that became 64-bit, is an error, not a
    misread value.
  - The error says to compile again.

## Licenses
castql is under the [MIT license](../LICENSE). This matters when you pass
compiled programs on to others, not when you run them yourself:
- A program contains castql's runtime, so include castql's license with it.
- A statically linked program also contains the C library. With glibc, that
  brings the conditions of the LGPL. `--dynamic` leaves the C and C++
  libraries out of the program.
- Libraries loaded when a program runs (libpq, libduckdb, libzstd, …) are
  not part of it.

The runtime's tables of letter cases and accents follow the
[Unicode Character Database](https://www.unicode.org/license.txt)
(© Unicode, Inc.).

## Architecture
Compilation runs in stages, each in its own module:

1. `src/project.rs` finds the queries and seeds, parses them with
   [sqlparser-rs](https://github.com/sqlparser-rs/sqlparser-rs) and orders
   them by their references.
2. `src/binder.rs` resolves names, checks types (rules in
   `src/functions.rs`) and builds a logical plan; subqueries are
   decorrelated here (Neumann & Kemper, BTW 2015). `src/collate.rs` rewrites
   collated comparisons to collation keys.
3. `src/ir.rs` is the logical plan, typed, with the order its rows come out
   in. `castql explain` prints it.
4. `src/optimizer.rs` inlines CTEs, folds constants, pushes filters down,
   turns outer joins into inner ones where it can, prunes columns and skips
   redundant sorts.
5. `src/codegen.rs` generates C++ in the produce/consume style (Neumann,
   VLDB 2011): operators fuse into loops and only hash tables, sorts and
   CTEs hold rows. Pipelines from a scan run on all threads (as in Leis et
   al., SIGMOD 2014, with a fixed split instead of morsels, to keep results
   deterministic).

`src/project_config.rs` reads the project format (`dbt_project.yml`,
profiles, YAML files, configs). `src/select.rs` implements the selection
syntax for the executor. `src/builtin_macros.rs` holds the builtin
macros, `src/snapshot.rs` the snapshot SQL, and `src/artifacts.rs` writes
`target/manifest.json`. `src/jinja.rs` renders templates (with
[minijinja](https://github.com/mitsuhiko/minijinja)). `src/dml.rs` compiles scripts: each statement becomes a query that gives the
table's new contents. `src/source.rs` resolves inputs (the place to add a
new kind); `src/types.rs`, `src/parquet.rs`, `src/json.rs`, `src/xlsx.rs` and
the database modules work out schemas; `src/driver.rs` compiles and writes
the manifest (`src/manifest.rs`), and `src/exec.rs` runs it, using only the
manifest and `src/graph.rs`.

The runtime in `runtime/` is embedded in `castql`: a header with the templates
and hot functions, and two `.cpp` files that are compiled once per compiler
into `target/runtime/` and linked into every program. Compiling a query
takes about 0.2–1 s.

## Testing
```sh
cargo test                                   # unit tests, example projects
pip install duckdb
python3 tests/duckdb/run.py [-v] [-k name]   # conformance tests
python3 tests/compat/run.py --reference CMD [-v] [-k project]   # compatibility tests
```
The compatibility tests are an optional check against a reference
implementation of the project format, a separate tool that castql does
not need or include. `--reference` (or `$CASTQL_REFERENCE`) names its
command; without one, the tests are skipped. They run each project in
`tests/compat/` through the reference (`build`) and, unchanged, through
castql, and compare every model's and snapshot's columns and rows, and
the test results. Each tool runs twice, with the files of a project's
`second_run/` in its `data/` before the second run. For a project with a
`packages.yml`, the reference tool installs the packages (`deps`, which
may need the network) and castql reads the same folder.
The conformance tests run the queries in `tests/duckdb/corpus/*.sql`
through `castql` and through DuckDB and compare the results; 1096 of 1097
agree. `CASTQL_THREADS=4 CASTQL_MIN_PART_BYTES=1` splits even tiny files across
threads. Tests on PostgreSQL and MariaDB start private servers when their
programs are installed, and are skipped otherwise.
