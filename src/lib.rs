//! castql: compiles SQL projects into native programs (`castqlc`) and runs
//! them from a manifest (`castql`).
//!
//! The executor side (`manifest`, `graph`, `exec`) does not use the compiler
//! modules, so that it can run where no compiler is installed.

mod artifacts;
mod binder;
mod builtin_macros;
mod codegen;
mod collate;
mod compiler;
mod dialect;
mod dml;
pub mod driver;
mod duckdb;
pub mod project_config;

/// Whether libduckdb can be loaded (it runs templates' `run_query` and
/// publishes results).
pub fn libduckdb_available() -> bool {
    duckdb::Session::memory().is_ok()
}
pub mod exec;
mod functions;
pub mod graph;
mod hash;
mod ir;
mod jinja;
mod json;
pub mod manifest;
mod minire;
mod mysql;
mod nested;
mod optimizer;
mod parquet;
mod postgres;
pub mod project;
pub mod select;
mod snapshot;
pub mod source;
mod sqlite;
mod temporal;
mod types;
mod xlsx;
