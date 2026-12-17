# Plan: castql for projects in the `dbt_project.yml` format

Goal: existing DuckDB projects in this format run unchanged. castql
behaves as such projects expect, and compiles every model to a native
program.

Ground rules:
- castql contains no third-party code: no macros, SQL or source copied or
  translated from other implementations of the format. Behaviour is
  matched from public documentation and by comparing results.
- Docs, names and comments describe the format neutrally. Only the names
  compatibility needs appear: `dbt_project.yml`, `dbt_packages/`, the
  `dbt` macro namespace, the snapshot meta columns (`dbt_scd_id`, …),
  `DBT_*` environment variables, `manifest.json` fields and the
  incremental aliases (`DBT_INTERNAL_SOURCE`, …).

## Decisions
- Two binaries:
  - `castqlc` compiles: it renders Jinja, binds and type-checks, generates
    C++, builds the binaries and writes `target/castql_manifest.json`,
    `target/manifest.json` and `target/compiled/**.sql`.
  - `castql` executes from the manifest (`build`, `run`, `test`, `seed`,
    `snapshot`). It never compiles itself. Before running, it calls
    `castqlc compile` if `castqlc` is installed and `--no-compile` was not
    given. Commands that belong to the compiler (`compile`, `emit`,
    `explain`, `graph`, `clean`) are forwarded to `castqlc`.
- The format's semantics everywhere. For example, selecting `x` runs only
  `x`, and `+x` also runs its upstream models. A model that was not
  selected must already have its output from an earlier run.
- `view` is inlined into the models that read it, like `ephemeral`. The
  default materialization is `view`, so a view that no model reads (a
  leaf) still writes its output. Otherwise a default project would produce
  nothing.
- The DuckDB conventions of the format win over castql's own:
  - the `external` materialization (`location`, `format`)
  - `meta.external_location` on sources
  - `profiles.yml` with `type: duckdb`

## Manifest
`target/castql_manifest.json` describes every node:
- its kind and materialization
- its dependencies
- its binary (and, for incremental models and snapshots, a second binary)
- its output file and the table files it writes
- its schema
- its compile error, if any

The executor reads only the manifest and never parses SQL.

## Jinja (minijinja, at compile time only)
Rendering happens in two passes:
1. **Parse.** Each model is rendered with stub objects. The calls to
   `ref`, `source` and `config` give the dependencies and the configs.
2. **Compile.** Models are rendered in dependency order with the real
   context. Upstream schemas are known by then, so
   `adapter.get_columns_in_relation` can work.

The context provides:
- `ref`, `source`, `config`, `var`, `env_var`
- `target`, `this`, `is_incremental()`
- `log`, `exceptions`, `return`
- macros from `macro-paths`, packages, and the builtin macros
- `run_query`, `statement`, `load_result`, `adapter.get_relation`

Bare table names (`FROM orders`) keep working next to `ref()`.

## Materializations
- `table` writes a file.
- `view` and `ephemeral` are spliced into their readers as CTEs, so the
  optimizer fuses them into one program.
- `incremental` is built as two binaries, a full one and an incremental one
  where `{{ this }}` is the previous output. The executor picks one by
  whether the output exists and by `--full-refresh`. The strategies
  `append`, `delete+insert` and `merge` use the DML scripts.
- `external` follows the DuckDB conventions.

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
   selection to the format's semantics.
2. Done: Jinja with two-pass rendering, macros, `target/compiled/`.
   Still open: a `run_started_at` that is a datetime object rather than a
   string.
3. Done: loading projects:
   - `dbt_project.yml`, the YAML files, the config hierarchy, profiles and
     targets
   - the full selection syntax
   - a compatibility suite (run a project through castql and a reference
     implementation, compare the outputs)
   - mutable lists and dicts in templates (`{% do cols.append(c) %}`)
   Still open: seed configs (`column_types`, `delimiter`), `alias` and
   `schema` configs, YAML selectors (`--selector`).
4. Done: data tests (generic and singular, with the format's names),
   `castql test` and `castql build` (failing tests skip what is
   downstream), `run_results.json`. Still open: `store_failures` into a
   database, unit tests, source freshness.
5. Done: views and ephemeral models inlined into their readers (a view
   nobody reads is written), incremental models (two programs;
   `delete+insert`, `append`, `merge`; `--full-refresh`), `external`
   (`location`, `format` csv/parquet), and publishing results to the
   profile's DuckDB file. The compatibility suite runs both tools twice,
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
7. Done:
   - packages in their namespaces, with dispatch and the project's
     `dispatch:` order. A project using a widely used utility package
     (`tests/compat/utils`) agrees with the reference.
   - `run_query`, `statement`/`load_result`, `load_relation` and
     `adapter.get_relation` at compile time, in libduckdb. A template
     that queries a model not built yet is deferred, and one that ran
     queries is compiled again when `castql` runs it.
   - snapshots: `{% snapshot %}` blocks and YAML snapshots, the
     timestamp and check strategies, `hard_deletes`, renamed meta columns
     (`tests/compat/snapshots`).
   - `target/manifest.json` (v12): it validates against the schema, and
     its lineage matches the reference's.
8. Done:
   - package models, seeds, snapshots, sources and tests are built, with
     the package's configs and vars under the root project's
     (`tests/compat/packages`).
   - castql's own builtin macros (`src/builtin_macros.rs`) and snapshot
     SQL, replacing third-party code; neutral names and docs.
   Still open: installing packages (`castqlc deps`), the same model name
   in two packages, legacy snapshot `target_schema`/`target_database`,
   snapshot `check_cols` columns added after the first run, YAML
   `description`s and `columns:` in the manifest, the `modules` context
   (`modules.re`, `modules.datetime`).
