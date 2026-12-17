# Plan: castql as a dbt-compatible tool

Goal: projects written for dbt-duckdb run unchanged. castql behaves as close
to dbt as possible, and compiles every model to a native program.

## Decisions
- Two binaries:
  - `castqlc` compiles: it renders Jinja, binds and type-checks, generates
    C++, builds the binaries and writes `target/manifest.json` and
    `target/compiled/**.sql`.
  - `castql` executes from the manifest, like `dbt build/run/test/seed`. It
    never compiles itself. Before running, it calls `castqlc compile` if
    `castqlc` is installed and `--no-compile` was not given. Commands that
    belong to the compiler (`compile`, `emit`, `explain`, `graph`, `clean`)
    are forwarded to `castqlc`.
- dbt semantics everywhere. For example, selecting `x` runs only `x`, and
  `+x` also runs its upstream models. A model that was not selected must
  already have its output from an earlier run.
- `view` is inlined into the models that read it, like `ephemeral`. dbt's
  default materialization is `view`, so a view that no model reads (a leaf)
  still writes its output. Otherwise a default project would produce
  nothing.
- dbt-duckdb conventions win over castql's own:
  - the `external` materialization (`location`, `format`)
  - `meta.external_location` on sources
  - `profiles.yml` with `type: duckdb`

## Manifest
`target/manifest.json` describes every node:
- its kind and materialization
- its dependencies
- its binary (and, for incremental models, a second binary)
- its output file and the table files it writes
- its schema
- the input files it was compiled against, with fingerprints
- its compile error, if any

The executor reads only the manifest and never parses SQL.

## Jinja (minijinja, at compile time only)
Rendering happens in two passes, as in dbt:
1. **Parse.** Each model is rendered with stub objects. The calls to
   `ref`, `source` and `config` give the dependencies and the configs.
2. **Compile.** Models are rendered in dependency order with the real
   context. Upstream schemas are known by then, so
   `adapter.get_columns_in_relation` can work.

The context provides:
- `ref`, `source`, `config`, `var`, `env_var`
- `target`, `this`, `is_incremental()`
- `log`, `exceptions`, `return`
- macros from `macro-paths`

`run_query` and `statement` are rejected at first, with a clear error. Bare
table names (`FROM orders`) keep working next to `ref()`.

## Materializations
- `table` writes a file.
- `view` and `ephemeral` are spliced into their readers as CTEs, so the
  optimizer fuses them into one program.
- `incremental` is built as two binaries, a full one and an incremental one
  where `{{ this }}` is the previous output. The executor picks one by
  whether the output exists and by `--full-refresh`. The strategies
  `append`, `delete+insert` and `merge` use the DML scripts.
- `external` follows dbt-duckdb.

## Tests
- Generic tests (`unique`, `not_null`, `accepted_values`, `relationships`,
  custom `{% test %}`) and singular tests are compiled into binaries.
- A test fails when it returns rows. `severity` and `store_failures` are
  supported.
- `castql build` runs each model's tests after the model and skips
  everything downstream of a failure.

## Deployable artifacts
- Connection strings are resolved from the environment at run time and are
  never compiled into a binary.
- Binaries check the schemas of their input files when they open them.
- (Dropped: fingerprints of the input files in the manifest; see phase 6.)

## Phases
1. Done: split into `castqlc` and `castql`, add the manifest, and switch
   selection to dbt's semantics.
2. Done: Jinja with two-pass rendering, macros, `target/compiled/`.
   Still open: the columns of seeds in `adapter.get_columns_in_relation`,
   `adapter.dispatch`, and a `run_started_at` that is a datetime object
   rather than a string.
3. Done: loading dbt projects:
   - `dbt_project.yml`, the YAML files, the config hierarchy, profiles and
     targets
   - the full selection syntax
   - a dbt-duckdb conformance suite (run a project through both, compare
     the outputs)
   - mutable lists and dicts in templates (`{% do cols.append(c) %}`)
   Still open: seed configs (`column_types`, `delimiter`), `alias` and
   `schema` configs, other packages' scoped vars, YAML selectors
   (`--selector`).
4. Done: data tests (generic, with dbt's names, and singular), `castql
   test` and `castql build` (failing tests skip what is downstream),
   `run_results.json`. Still open: `store_failures` into a database,
   unit tests (dbt 1.8), source freshness.
5. Done: views and ephemeral models inlined into their readers (a view
   nobody reads is written), incremental models (two programs;
   `delete+insert`, `append`, `merge`; `--full-refresh`), `external`
   (`location`, `format` csv/parquet), and publishing results to the
   profile's DuckDB file. The dbt conformance suite runs both tools twice,
   with new data before the second run. Still open: `on_schema_change`
   other than `ignore`, `microbatch`, `merge` with update-column lists,
   publishing inlined views as DuckDB views, external `partition_by`.
6. Done: connection strings resolve what `env_var()` gave from the
   environment at run time (`${NAME}` in the program); secret values are
   hidden in `target/compiled/` and messages; Parquet and DuckDB inputs
   are type-checked when opened (CSV already was). Decided against: file
   fingerprints in the manifest. Data files change between runs by
   design, so a warning would fire on every run, and the checks at open
   catch the changes that matter (columns and types).
7. Later: packages (`dbt_utils`, `adapter.dispatch`), snapshots, a
   dbt-compatible `manifest.json`, `run_query` at compile time.
