//! castql: compiles SQL projects into native programs (`castqlc`) and runs
//! them from a manifest (`castql`).
//!
//! The executor side (`manifest`, `graph`, `exec`) does not use the compiler
//! modules, so that it can run where no compiler is installed.

mod binder;
mod codegen;
mod collate;
mod compiler;
pub mod dbt;
mod dialect;
mod dml;
pub mod driver;
mod duckdb;
pub mod exec;
mod functions;
pub mod graph;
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
pub mod source;
mod sqlite;
mod temporal;
mod types;
mod xlsx;
