//! Compilation pipeline of one query:
//!
//! ```text
//! sqlparser AST --binder--> logical plan --collate--> --optimizer--> logical plan --codegen--> C++
//! ```

pub use crate::binder::Catalog;
use crate::types::Schema;
use crate::{binder, codegen, collate, optimizer};
use sqlparser::ast::Query;

pub struct Compiled {
    pub cpp: String,
    pub schema: Schema,
    pub plan: String,
    /// The tables a script writes, as it leaves them (see dml.rs).
    pub tables: Vec<(String, binder::TableInfo)>,
}

/// Compiles a query file: a SELECT query, or a script (see dml.rs).
pub fn compile(name: &str, m: &crate::project::Model, cat: &Catalog) -> Result<Compiled, String> {
    match &m.query {
        Some(q) if m.script.is_empty() => compile_model(name, q, cat),
        _ => crate::dml::compile_script(name, m, cat),
    }
}

pub fn compile_model(name: &str, query: &Query, cat: &Catalog) -> Result<Compiled, String> {
    let mut program = binder::bind(query, cat)?;
    collate::apply(&mut program)?;
    let program = optimizer::optimize(program);
    let cpp = codegen::generate(name, &program)?;
    Ok(Compiled {
        cpp,
        schema: program.schema(),
        plan: program.explain(),
        tables: vec![],
    })
}
