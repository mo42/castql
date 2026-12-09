# sqlc reference

Details behind the [README](../README.md): project layout, execution, types,
the supported SQL, architecture and testing.

## Project layout
```text
my_project/
  seeds/*.csv          input tables, referenced by file name: FROM customers
  seeds/*.parquet
  models/**/*.sql      one SELECT per file, the file name is the query name
  target/              build/<m>.cpp, bin/<m>, out/<m>.csv|parquet, runtime/, schemas/  (generated)
```
A query references other queries and seeds by name. `sqlc` extracts these
references, builds the dependency graph, rejects cycles
(`dependency cycle detected: a -> b -> a`) and processes queries in
topological order. A quoted path such as `FROM 'data/raw.csv'` or
`FROM 'data/events.parquet'` reads a file relative to the project root; the
extension selects the format, and `read_csv(...)` / `read_parquet(...)` set
it explicitly. Without a `models/` directory, the `*.sql` files in the
project root are the queries.

A query that other queries read is written as Parquet (`out/<m>.parquet`,
plain and uncompressed, so it is fast to write and to read back, and lossless
for every type); the others are written as CSV (`out/<m>.csv`). Reading an
intermediate result from Parquet instead of CSV made downstream queries
1.3–13× faster in our benchmark (10M rows).

## Usage
```sh
sqlc run   -p examples/shop                 # build what changed, run everything
sqlc run   -p examples/shop customer_revenue  # a query plus its upstream deps
sqlc build -p examples/shop                 # compile only
sqlc graph -p examples/shop                 # order, dependencies, output schemas
sqlc emit  -p examples/shop order_lines     # show the generated C++
sqlc explain -p examples/shop order_lines  # show the optimized logical plan
sqlc clean -p examples/shop
```
```text
$ sqlc run -p examples/shop
[1/6] OK    stg_orders                            8 rows       1 ms
[2/6] OK    order_lines                           7 rows       1 ms
[3/6] OK    category_daily                        6 rows       1 ms
[4/6] OK    customer_revenue                      5 rows       1 ms
[5/6] OK    revenue_by_country                    3 rows       1 ms
[6/6] OK    top_customers                         3 rows       1 ms
Done. OK=6 ERROR=0 SKIP=0
```
Queries are compiled in parallel. A query is only recompiled when its
generated source changes (for example when its SQL, an upstream schema or a
seed's inferred schema changes). Queries run in parallel waves. If a query
fails to compile or run, it is reported as `ERROR`, everything downstream of it
is reported as `SKIP`, and all independent queries still run.

A C++20 compiler is needed at build time (`c++` by default; override it with
`CXX` or `--cxx`). Both GCC and Clang work: Clang compiles queries about twice
as fast and produces smaller binaries, GCC's binaries were up to 20% faster
in our benchmarks. Binaries are built with `-march=native` for the local
machine (`--portable` turns this off).

Binaries are linked statically, since they are typically run again and again
and a static binary starts about 1 ms faster. This needs the static C and C++
libraries (e.g. `glibc-static` and `libstdc++-static`); without them, `sqlc`
links libstdc++ statically or, failing that, everything dynamically, and says
so once. `--dynamic` turns static linking off. (A fully static binary still
loads zlib, libzstd or libbrotlidec dynamically for Parquet files that use
those codecs.)

Each binary is standalone: `target/bin/<query> [OUTPUT]` writes to the
given file (Parquet if it ends in `.parquet`, otherwise CSV), or to stdout.
It reads its inputs relative to the working directory, which `sqlc run` sets
to the project root.

## Execution
Binaries use all cores: a pipeline reading a file (from the scan up to its
hash table, sort, heap or output) runs on one thread per core, each reading
a contiguous part of the file (CSV byte ranges split at record boundaries,
Parquet row groups) into its own state. The states are merged in file order,
so results are byte for byte the same as on one thread (except for the last
digits of floating-point sums). When several queries run in the same wave,
they share the cores. `SQLC_THREADS=n` sets the number of threads. CSV split
points are found by counting quotes; if a stray quote inside an unquoted
field misplaces one, the binary notices and runs again on one thread.

- Hash tables are flat (open addressing), keep their entries in the order
  first inserted, and store aggregate groups in their entries.
- `GROUP BY` and `DISTINCT` adapt to the number of groups: each thread
  aggregates into its own table until it holds 32K groups (about what fits
  in cache); rows of further groups are then partitioned by hash, and the
  partitions are aggregated in parallel, each in a table that fits in
  cache. Groups still come out in the order first seen.
- Sorts radix-sort in parallel. Small rows of fixed-size values are sorted
  directly, with the radix digits computed from the typed fields; other rows
  are sorted through normalized keys.
- Window functions hash rows into partitions and evaluate the partitions in
  parallel.
- Sorted, windowed or grouped rows are passed on to the next pipeline in
  parallel, in contiguous ranges.

The compiler knows the order of every query's output that ends in
`ORDER BY`, and how that order survives filters, projections, joins (on
their left side), `LIMIT`, `DISTINCT` and grouping. A downstream `ORDER BY`
that the known order already satisfies is skipped, and so are the
partitioning and sorting of a window whose input is sorted by its
`PARTITION BY` and then its `ORDER BY` columns (`sqlc explain` shows
`sort skipped` / `input presorted`). The rows are still checked to arrive in
that order: an upstream file that is stale or was edited is an error, not a
wrong result.

## Example
`examples/shop/models/customer_revenue.sql`:
```sql
WITH per_customer AS (
  SELECT customer_id, COUNT(*) AS orders, SUM(amount) AS revenue
  FROM order_lines                      -- another query
  GROUP BY customer_id
)
SELECT c.id AS customer_id, c.name,
       COALESCE(c.country, 'unknown') AS country,
       COALESCE(pc.orders, 0) AS orders,
       COALESCE(pc.revenue, 0.0) AS revenue,
       CASE WHEN pc.revenue >= 100 THEN 'gold'
            WHEN pc.revenue > 0 THEN 'silver'
            ELSE 'none' END AS tier
FROM customers c                        -- a seed
LEFT JOIN per_customer pc ON pc.customer_id = c.id
ORDER BY revenue DESC, customer_id
```
The generated program declares one struct per relation, for example
`struct Src0 { int64_t c0; std::string c1; std::optional<std::string> c2; }`.
It builds a hash table on `per_customer`, probes it once per customer and
writes the CSV result.

## SQL dialect
`sqlc` targets the [DuckDB](https://duckdb.org) dialect: queries are parsed
with DuckDB syntax and evaluated with DuckDB semantics wherever they are
supported (`/` is float division and `//` integer division, integer overflow
is an error, NULLs sort last by default, DOUBLEs print as `100.0`,
`GROUP BY ALL`, `ORDER BY ALL`, `SELECT * EXCLUDE`, `read_parquet('f.parquet')`,
…). Conformance is measured against DuckDB itself, see [Testing](#testing).

## Types
Every column has a static type and can be nullable or `NOT NULL`:
`TINYINT SMALLINT INTEGER BIGINT HUGEINT`, the unsigned `UTINYINT …
UBIGINT`, `DOUBLE`, `DECIMAL(w,s)`, `VARCHAR`, `BOOLEAN`, `DATE`, `TIME`,
`TIMESTAMP`, `TIMESTAMP WITH TIME ZONE` and `INTERVAL`. Type errors are reported at compile time:
```text
error: models/bad.sql: in SELECT `a + b`: type error: operator + needs numeric operands (got BIGINT NOT NULL, VARCHAR NOT NULL)
```
- Seed and CSV schemas are inferred at compile time from all values. The
  narrowest of BOOLEAN, BIGINT, DOUBLE, DATE, TIMESTAMP (ISO 8601),
  TIMESTAMP WITH TIME ZONE (with a UTC offset such as `+01` or `Z`), TIME
  and VARCHAR is chosen, and empty cells are NULL. A header cell can fix a type,
  e.g. `amount:<double>`, `day:<date>` or `"price:<decimal(10,2)>"` (quoted
  because of the comma; also `name:N:<type>`). This is needed for columns
  with no values and for exact decimals.
- Parquet schemas come from the file's metadata: integers of every width,
  `FLOAT`/`DOUBLE` (as `DOUBLE`), `DECIMAL`, strings (also `ENUM`, `JSON`,
  `UUID` and binary data, as `VARCHAR`), `BOOLEAN`, `DATE`, `TIME`,
  `TIMESTAMP` (any unit, also `INT96`; adjusted to UTC it is `TIMESTAMP
  WITH TIME ZONE`) and `INTERVAL`. An optional column is
  `NOT NULL` if the file's statistics record no NULLs.
- Integer types follow DuckDB's promotion rules, and overflow is an error.
  `SUM` of integers is `HUGEINT`.
- `DECIMAL(w,s)` is a 128-bit integer scaled by 10^s and follows DuckDB's
  rules: `1.50` is `DECIMAL(3,2)`, `+`/`-` align the scales, `*` adds them,
  `/` is `DOUBLE`, and `SUM` is `DECIMAL(38,s)`.
- `DATE` is days and `TIMESTAMP` microseconds since 1970-01-01 (no time
  zones), `TIME` microseconds since midnight; `INTERVAL` is (months, days,
  microseconds). They print like DuckDB: `2024-01-15`, `2024-01-15
  10:00:00.5`, `10:00:00`, `1 year 2 months 03:00:00`.
- `TIMESTAMP WITH TIME ZONE` (`TIMESTAMPTZ`) is microseconds since
  1970-01-01 UTC. As in DuckDB it is shown, and taken apart by `year()`,
  `date_trunc` & co., in the session time zone: the `TZ` environment
  variable of the compiled program, else `/etc/localtime`, read from the tz
  database (`/usr/share/zoneinfo`). Adding days or months keeps the local
  time of day across daylight saving changes; `epoch`, `time_bucket` and
  differences below a day count elapsed time. `now()` / `current_timestamp`
  is the time the query started.
- A string literal compared with a typed value is cast at compile time:
  `WHERE day >= '2024-01-01'`, `WHERE id = '2'` (an invalid literal is a
  compile error).
- Query outputs carry the exact schema computed by the compiler.
- NULL follows SQL semantics: operators propagate it, AND/OR/NOT use
  three-valued logic, aggregates ignore it, and `ORDER BY` puts NULLs last
  unless `NULLS FIRST` is given.

## Supported SQL
`sqlc` is an analytical engine: it compiles queries (`SELECT`, `WITH`,
`VALUES`) over CSV and Parquet files, seeds and other queries. DDL and DML
(`CREATE`, `INSERT`, …) are out of scope.

- `SELECT [DISTINCT | DISTINCT ON (...)]` with expressions, aliases, `*` and
  `t.*`, and DuckDB's star expressions: `* EXCLUDE (...)`, `* REPLACE (expr
  AS col)`, `* RENAME (a AS b)`, `* ILIKE 'pat'`, and `COLUMNS('regex')`,
  `COLUMNS(*)`, `COLUMNS(['a', 'b'])`, `COLUMNS(lambda c: ...)`, also inside
  expressions (`max(COLUMNS('x|y'))`) and in `WHERE`
- `FROM` tables, seeds, other queries, file paths (`'x.csv'`, `'x.parquet'`,
  `read_csv('x.csv')`, `read_parquet('x.parquet')`, `parquet_scan(...)`),
  derived tables `(SELECT ...) AS t`, `LATERAL` subqueries, `VALUES`,
  `range(...)` / `generate_series(...)` (integers or timestamps with an
  interval step), and `WITH [RECURSIVE]` CTEs
- `[INNER] JOIN`, `LEFT / RIGHT / FULL [OUTER] JOIN`, `CROSS JOIN`,
  `NATURAL JOIN`, `SEMI JOIN`, `ANTI JOIN`, `[LEFT] JOIN LATERAL` and comma
  joins, with `ON` or `USING`. Equality conditions (in `ON` or in `WHERE`)
  become hash joins; other conditions are evaluated in a nested loop.
- Subqueries in expressions, correlated or not: scalar `(SELECT ...)`,
  `[NOT] IN (SELECT ...)`, `[NOT] EXISTS (...)` and `op ANY / SOME / ALL
  (SELECT ...)`, in `SELECT`, `WHERE`, `HAVING`, `ORDER BY`, `JOIN … ON`
  and inside aggregates. Outer references may appear anywhere in the
  subquery, also under `LIMIT`, `DISTINCT`, set operations, window
  functions and outer joins. Subqueries are decorrelated into joins (semi,
  anti, mark and single joins): equality conditions on outer columns are
  pulled up, and other subqueries are evaluated once per distinct value of
  the outer columns they read.
- `WHERE`, `GROUP BY` (expressions, positions, aliases, `ALL`, `GROUPING
  SETS`, `ROLLUP`, `CUBE`, with `grouping()` / `grouping_id()`), `HAVING`,
  `QUALIFY`
- Aggregates, each with `DISTINCT` and `FILTER (WHERE ...)`: `count sum avg
  min max string_agg count_if bool_and bool_or arg_min arg_max (min_by
  max_by) median quantile_cont quantile_disc (also as percentile_cont /
  percentile_disc WITHIN GROUP) mode first last any_value product geomean
  fsum stddev var_* corr covar_* regr_* skewness kurtosis entropy
  approx_count_distinct bit_and bit_or bit_xor`. Order-sensitive aggregates
  take `ORDER BY`: `first(x ORDER BY t DESC)`, `string_agg(x, ',' ORDER BY
  y)`.
- `ORDER BY` (names, positions, expressions, `ALL`, `ASC/DESC`, `NULLS FIRST/LAST`),
  `LIMIT`, `OFFSET`; `#n` positional column references
- `UNION`, `INTERSECT`, `EXCEPT`, each with `ALL`, and `UNION [ALL] BY NAME`
- Window functions with `PARTITION BY`, `ORDER BY`, `ROWS`, `RANGE` and
  `GROUPS` frames (`UNBOUNDED`, `CURRENT ROW`, `n PRECEDING/FOLLOWING`;
  `RANGE` offsets may be numbers or intervals) and named windows (`WINDOW w
  AS (...)`), with `EXCLUDE CURRENT ROW / GROUP / TIES / NO OTHERS`:
  `row_number rank dense_rank percent_rank cume_dist ntile lag lead
  first_value last_value nth_value` (the last five with `IGNORE NULLS`) and
  every aggregate above, with `DISTINCT`, `FILTER` and (for order-sensitive
  aggregates) `ORDER BY`
- `COLLATE NOCASE`, `NOACCENT`, `NOACCENT.NOCASE` and `C` / `POSIX`: the
  collation belongs to the VARCHAR type and carries through expressions and
  subqueries; it applies to comparisons, `LIKE`, `IN`, joins, `ORDER BY`,
  `GROUP BY`, `DISTINCT`, `PARTITION BY`, `min` / `max` and `count(DISTINCT)`
- Operators: `+ - * / // % ^ **`, comparisons, `AND OR NOT`, `||`, bitwise
  `& | << >> ~` (and `xor()`), `IS [NOT] NULL`, `IS [NOT] DISTINCT FROM`, `IS [NOT]
  TRUE/FALSE`, `[NOT] IN (...)`, `[NOT] BETWEEN`, `[NOT] LIKE / ILIKE
  [ESCAPE]`, `SIMILAR TO`, `GLOB`, `~ !~ ~* !~*` (regex), `^@` (starts
  with), `CASE`, `CAST(x AS type)` / `x::type`, `TRY_CAST`
- Literals: `DATE '...'`, `TIME '...'`, `TIMESTAMP '...'`, `INTERVAL '1 day 2
  hours'`, `INTERVAL 3 DAY`, `INTERVAL (n) DAY`, `E'...'` escape strings;
  date arithmetic (`date + 1`, `date - date`, `ts - ts`, `± INTERVAL`,
  `INTERVAL * n`, `date + time`)
- String functions: `upper lower length strlen bit_length trim ltrim rtrim
  replace substr left right repeat lpad rpad reverse concat concat_ws
  split_part strpos instr position starts_with ends_with contains ascii chr
  unicode translate format printf md5 sha1 sha256 hash strip_accents levenshtein
  damerau_levenshtein hamming jaccard jaro_similarity
  jaro_winkler_similarity`, and the regular expression functions
  `regexp_matches regexp_full_match regexp_replace regexp_extract` (RE2
  syntax, run by a built-in linear-time engine)
- Math functions: `abs sign round floor ceil trunc sqrt cbrt exp ln log log2
  log10 pow power pi sin cos tan asin acos atan atan2 degrees radians gcd lcm
  factorial bit_count isnan isinf isfinite greatest least`, and `coalesce
  ifnull nullif if typeof`
- Date functions: `date_part / extract`, `date_trunc`, `date_diff`,
  `date_sub`, `age`, `time_bucket`, `strftime`, `strptime / try_strptime`,
  `year month day hour minute second millisecond microsecond nanosecond
  quarter week dayofweek dayofyear isodow isoyear yearweek era julian`,
  `epoch epoch_ms epoch_us epoch_ns`, `last_day`, `make_date`, `make_time`,
  `make_timestamp`, `make_timestamptz`, `to_timestamp`, `monthname`,
  `dayname`, `date_add`, `to_days` & co., `current_date / today()`, `now() /
  current_timestamp / get_current_timestamp()`, `timezone(zone, x)` / `x AT
  TIME ZONE zone`; `strptime` with `%z` (UTC offset) or `%Z` (zone name)
  gives `TIMESTAMP WITH TIME ZONE`

Parquet files are read with all standard encodings (dictionary, RLE, delta,
byte stream split), data pages v1 and v2, and the SNAPPY, LZ4 and LZ4_RAW
codecs; GZIP, ZSTD and BROTLI use the system's zlib, libzstd and
libbrotlidec, which are loaded when a file needs them.

What is not supported yet is listed in the [README](../README.md#missing-compared-to-duckdb).

## Architecture
Compilation runs in stages, each in its own module:

1. `src/project.rs`: discovers queries and seeds, parses them with
   [sqlparser-rs](https://github.com/sqlparser-rs/sqlparser-rs) (DuckDB
   dialect), extracts table references (respecting CTE scoping), topological
   sort and cycle detection.
2. `src/binder.rs`: resolves names and scopes, type-checks every expression
   (typing rules in `src/functions.rs`) and builds a logical plan.
   Subqueries are decorrelated here (Neumann & Kemper, BTW 2015; the
   general case, through the domain of outer values, in
   `src/binder/unnest.rs`). `src/collate.rs` then rewrites collated
   comparisons, sorts and groupings to work on collation keys.
3. `src/ir.rs`: the logical plan (`Scan`, `Filter`, `Project`, `Join` of
   kind inner/left/right/full/semi/anti/mark/single, `Aggregate`, `Window`,
   `Sort`, `Ordered`, `Limit`, `Distinct`, `Union`, `SetOp`, `Recursive`, …)
   over typed expressions with globally unique column ids, and the inference
   of the order a plan's rows come out in. `sqlc explain` prints it.
4. `src/optimizer.rs`: plan rewrites: inlining of single-use CTEs, constant
   folding, filter pushdown (through projections, grouped aggregates, `UNION
   ALL` and into join conditions), LEFT to INNER join conversion when a
   filter rejects the NULL-extended rows, column pruning (also of
   materialized CTEs), and skipping sorts whose input is already in order.
5. `src/codegen.rs`: produce/consume code generation (Neumann, VLDB 2011):
   pipelines are fused into loops, and only pipeline breakers (hash tables,
   sorts, CTEs) materialize. A pipeline from a file scan to a breaker with
   per-thread state runs in parallel (Leis et al., SIGMOD 2014, with a static
   partition of the file instead of dynamic morsels, to keep results
   deterministic); operators that depend on row order (LIMIT, RIGHT/FULL
   join probes, UNION) run their input on one thread. Hash join build sides
   are partitioned by hash and the partitions built in parallel; probes in
   a scan's loop are staged in batches of 16 rows with their hash-table
   slots prefetched, so the cache misses overlap (as in Menon et al., VLDB
   2017). Window partitions are found while the rows are collected. Sorts
   (and windows over one partition) radix-sort the rows straight from the
   threads' buffers, which get room for the rows their scan expects; a
   partition too big for one thread is evaluated on several. Per-thread
   state is kept on separate cache lines.

`src/compiler.rs` ties the stages together, `src/source.rs` resolves sources
(location and format; the place to add new kinds), `src/types.rs` holds
types, schemas and CSV schema inference, `src/parquet.rs` reads Parquet
schemas, `src/temporal.rs` parses dates, intervals and decimals at compile
time, and `src/driver.rs` does cached parallel compilation and wave-parallel
execution.

The runtime support code (CSV and Parquet I/O, NULL-aware and
overflow-checked operators, dates, decimals, hash tables, sorting) has three
parts. `runtime/sqlc_runtime.hpp` holds the templates and small hot
functions, which inline into the generated code. `runtime/sqlc_runtime.cpp`
holds everything else, except Parquet and decompression, which are in
`runtime/sqlc_io.cpp`. All are embedded in `sqlc`. On the first build,
`sqlc` compiles the `.cpp` files and a precompiled header once per compiler
and flags into `target/runtime/<key>/`. Every query then includes the header
and links the object files, and `--gc-sections` drops the functions a query
doesn't use. Query programs (`sqlc emit`) start with
`#include "sqlc_runtime.hpp"`. Compiled this way, a query takes about
0.2–1 s instead of 1–2 s.

## Testing
```sh
cargo test                                   # unit tests, example projects
pip install duckdb
python3 tests/duckdb/run.py [-v] [-k name]   # conformance against DuckDB
```
The conformance harness runs every query in `tests/duckdb/corpus/*.sql`
through both `sqlc` and DuckDB and compares the results. Run it with
`SQLC_THREADS=4 SQLC_MIN_PART_BYTES=1` to split even the tiny test files
across threads. Queries sqlc rejects are reported as `UNSUPPORTED`; together
they form the roadmap. Currently 607/608 pass, with 0 wrong results. The
Parquet seeds are generated by `tests/duckdb/tools/make_parquet_seeds.py`.
