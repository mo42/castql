//! Compilation pipeline of one model:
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
    })
}
