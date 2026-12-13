//! Scripts: queries that write tables. `CREATE TABLE`, `INSERT`, `UPDATE`,
//! `DELETE`, `TRUNCATE` and `DROP TABLE` run in order, but a
//! table is a file: `t` is `target/out/t.parquet`, and a quoted path such
//! as `'data/events.csv'` is that file (CSV or Parquet, by its extension).
//!
//! Each statement is compiled as a query giving the table's new contents
//! (see `binder::bind_write`), plus a flag column marking the rows it
//! affected. The program writes each new version of a table to a staging
//! file next to it and, once every statement has run, moves the last
//! version into place (and removes dropped tables): a script that fails
//! changes no file.

use crate::binder::{bind_write, Catalog, TableInfo, WriteStmt};
use crate::compiler::Compiled;
use crate::ir::Program;
use crate::project::{ref_key, table_ref, Model, TableRef};
use crate::source::Format;
use crate::types::{Col, Schema, Ty};
use sqlparser::ast::{
    self, AssignmentTarget, ColumnOption, FromTable, ObjectType, Statement, TableFactor,
    TableObject,
};
use std::collections::BTreeMap;

type R<T> = Result<T, String>;

/// The table a script statement writes; an error for other statements and
/// for clauses castql does not support.
pub fn target(s: &Statement) -> R<TableRef> {
    let unsupported = |what: &str| Err(format!("{what} is not supported"));
    let one = |names: &[ast::ObjectName], what: &str| -> R<TableRef> {
        match names {
            [n] => Ok(table_ref(n)),
            _ => Err(format!("{what} of several tables is not supported")),
        }
    };
    match s {
        Statement::CreateTable(c) => {
            if c.temporary {
                return unsupported("CREATE TEMPORARY TABLE (tables are files)");
            }
            if !c.constraints.is_empty() {
                return unsupported(
                    "a table constraint (PRIMARY KEY, UNIQUE, CHECK, FOREIGN KEY; files keep none)",
                );
            }
            Ok(table_ref(&c.name))
        }
        Statement::Insert(i) => {
            if i.or.is_some() || i.on.is_some() || i.replace_into || i.ignore {
                return unsupported("INSERT OR REPLACE / ON CONFLICT");
            }
            if i.returning.is_some() {
                return unsupported("RETURNING");
            }
            if i.overwrite || i.partitioned.is_some() || !i.assignments.is_empty() {
                return unsupported("this form of INSERT");
            }
            match &i.table {
                TableObject::TableName(n) => Ok(table_ref(n)),
                _ => unsupported("INSERT INTO a table function"),
            }
        }
        Statement::Update(u) => {
            if u.returning.is_some() {
                return unsupported("RETURNING");
            }
            if !u.order_by.is_empty() || u.limit.is_some() || u.or.is_some() {
                return unsupported("this form of UPDATE");
            }
            match &u.table.relation {
                TableFactor::Table { name, args: None, .. } if u.table.joins.is_empty() => {
                    Ok(table_ref(name))
                }
                _ => unsupported("UPDATE of a join"),
            }
        }
        Statement::Delete(d) => {
            if d.returning.is_some() {
                return unsupported("RETURNING");
            }
            if !d.tables.is_empty() || !d.order_by.is_empty() || d.limit.is_some() {
                return unsupported("this form of DELETE");
            }
            let (FromTable::WithFromKeyword(f) | FromTable::WithoutKeyword(f)) = &d.from;
            match f.as_slice() {
                [t] if t.joins.is_empty() => match &t.relation {
                    TableFactor::Table { name, args: None, .. } => Ok(table_ref(name)),
                    _ => unsupported("DELETE from this kind of table"),
                },
                _ => unsupported("DELETE from several tables"),
            }
        }
        Statement::Truncate(t) => {
            let names: Vec<ast::ObjectName> = t.table_names.iter().map(|n| n.name.clone()).collect();
            one(&names, "TRUNCATE")
        }
        Statement::Drop {
            object_type: ObjectType::Table,
            names,
            ..
        } => one(names, "DROP TABLE"),
        other => Err(format!(
            "a query file holds SELECT queries and CREATE TABLE, INSERT, UPDATE, DELETE, TRUNCATE and DROP TABLE statements; found: {}",
            other.to_string().lines().next().unwrap_or("")
        )),
    }
}

/// The format of a table written to file `p`.
pub fn file_format(p: &str) -> R<Format> {
    let lower = p.to_ascii_lowercase();
    if lower.ends_with(".parquet") {
        Ok(Format::Parquet)
    } else if lower.ends_with(".csv") {
        Ok(Format::Csv)
    } else {
        Err(format!(
            "cannot write table '{p}': tables are written to .csv and .parquet files"
        ))
    }
}

/// A table of the script, by its slot.
pub struct Slot {
    pub name: String,
    /// The file, relative to the project root.
    pub path: String,
}

pub enum Step {
    /// The statement's query writes the table's new version.
    Write {
        slot: usize,
        /// CREATE TABLE: (OR REPLACE, IF NOT EXISTS).
        create: Option<(bool, bool)>,
        program: Program,
        sql: String,
    },
    Drop {
        slot: usize,
        if_exists: bool,
        sql: String,
    },
}

/// Compiles a script: its statements, then its SELECT query (if any).
pub fn compile_script(name: &str, m: &Model, cat: &Catalog) -> R<Compiled> {
    let mut tables: BTreeMap<String, TableInfo> = cat.tables.clone();
    let mut slots: Vec<Slot> = vec![];
    let mut keys: Vec<String> = vec![];
    let mut steps: Vec<Step> = vec![];
    for s in &m.script {
        let r = target(s)?;
        let key = ref_key(&r);
        let slot = match keys.iter().position(|k| *k == key) {
            Some(i) => i,
            None => {
                let (tname, path, format) = match &r {
                    TableRef::Name(n) => (
                        n.clone(),
                        format!("{}/{n}.parquet", crate::driver::OUT_DIR),
                        Format::Parquet,
                    ),
                    TableRef::Path(p) => (
                        p.clone(),
                        p.strip_prefix("./").unwrap_or(p).to_string(),
                        file_format(p)?,
                    ),
                };
                // A table the script did not create: the file's columns.
                let full = cat.root.join(&path);
                if full.is_file() {
                    let schema = file_schema(cat, &path, format)?;
                    tables.insert(
                        key.clone(),
                        TableInfo {
                            name: tname.clone(),
                            path: path.clone(),
                            format,
                            schema,
                            defaults: vec![],
                            slot: Some(slots.len()),
                        },
                    );
                } else {
                    // (Not one the catalog knows from elsewhere either.)
                    tables.remove(&key);
                }
                slots.push(Slot { name: tname, path });
                keys.push(key.clone());
                slots.len() - 1
            }
        };
        let known = tables.get(&key).cloned();
        let missing = || {
            format!(
                "Catalog Error: Table with name {} does not exist!",
                slots[slot].name
            )
        };
        let base = TableInfo {
            name: slots[slot].name.clone(),
            path: slots[slot].path.clone(),
            format: file_format_of(&slots[slot].path),
            schema: Schema {
                cols: vec![],
                order: vec![],
            },
            defaults: vec![],
            slot: Some(slot),
        };
        let sql = s.to_string();
        let local = Catalog {
            tables: &tables,
            ..*cat
        };
        let (program, info, create) = match s {
            Statement::CreateTable(c) => {
                let (program, info) = if let Some(q) = &c.query {
                    if !c.columns.is_empty() {
                        return Err("CREATE TABLE with both columns and AS is not supported".into());
                    }
                    let p = bind_write(&WriteStmt::Create(q), &base, &key, &local)?;
                    let out = p.root.output();
                    let cols = p.names[..out.len() - 1]
                        .iter()
                        .zip(&out)
                        .map(|(n, c)| Col {
                            name: n.clone(),
                            ty: Ty::new(p.ty(*c).storable().base, true),
                        })
                        .collect();
                    let info = TableInfo {
                        schema: Schema {
                            cols,
                            order: vec![],
                        },
                        ..base.clone()
                    };
                    (p, info)
                } else {
                    let mut cols = vec![];
                    let mut defaults = vec![];
                    for c in &c.columns {
                        if cols
                            .iter()
                            .any(|x: &Col| x.name.eq_ignore_ascii_case(&c.name.value))
                        {
                            return Err(format!(
                                "Catalog Error: Column with name {} already exists!",
                                c.name.value
                            ));
                        }
                        let b = crate::functions::type_base(&c.data_type.to_string())?;
                        let mut nullable = true;
                        let mut default = None;
                        for o in &c.options {
                            match &o.option {
                                ColumnOption::Null => nullable = true,
                                ColumnOption::NotNull => nullable = false,
                                ColumnOption::Default(e) => default = Some(e.clone()),
                                other => {
                                    return Err(format!(
                                        "column option {other} is not supported (files keep no constraints)"
                                    ))
                                }
                            }
                        }
                        cols.push(Col {
                            name: c.name.value.clone(),
                            ty: Ty::new(b, nullable),
                        });
                        defaults.push(default);
                    }
                    let info = TableInfo {
                        schema: Schema {
                            cols,
                            order: vec![],
                        },
                        defaults,
                        ..base.clone()
                    };
                    let p = bind_write(&WriteStmt::Empty, &info, &key, &local)?;
                    (p, info)
                };
                // CREATE TABLE IF NOT EXISTS keeps a table that exists.
                let info = match (&known, c.if_not_exists) {
                    (Some(k), true) => k.clone(),
                    _ => info,
                };
                (program, Some(info), Some((c.or_replace, c.if_not_exists)))
            }
            Statement::Insert(i) => {
                let t = known.ok_or_else(missing)?;
                let columns = i.columns.iter().map(|c| last_part(c)).collect();
                let w = WriteStmt::Insert {
                    src: i.source.as_deref(),
                    columns,
                    by_name: i.by_name,
                };
                (bind_write(&w, &t, &key, &local)?, Some(t), None)
            }
            Statement::Update(u) => {
                let t = known.ok_or_else(missing)?;
                let mut set: Vec<(usize, &ast::Expr)> = vec![];
                for a in &u.assignments {
                    let AssignmentTarget::ColumnName(c) = &a.target else {
                        return Err("UPDATE of a tuple of columns is not supported".into());
                    };
                    let c = last_part(c);
                    let i = t
                        .schema
                        .cols
                        .iter()
                        .position(|x| x.name.eq_ignore_ascii_case(&c))
                        .ok_or_else(|| {
                            format!(
                                "Binder Error: Referenced update column {c} not found in table!"
                            )
                        })?;
                    if set.iter().any(|(j, _)| *j == i) {
                        return Err(format!(
                            "Binder Error: Multiple assignments to same column \"{c}\""
                        ));
                    }
                    set.push((i, &a.value));
                }
                let from: &[ast::TableWithJoins] = match &u.from {
                    Some(
                        ast::UpdateTableFromKind::BeforeSet(f)
                        | ast::UpdateTableFromKind::AfterSet(f),
                    ) => f,
                    None => &[],
                };
                let w = WriteStmt::Update {
                    alias: alias_of(&u.table.relation),
                    set,
                    from,
                    selection: u.selection.as_ref(),
                };
                (bind_write(&w, &t, &key, &local)?, Some(t), None)
            }
            Statement::Delete(d) => {
                let t = known.ok_or_else(missing)?;
                let (FromTable::WithFromKeyword(f) | FromTable::WithoutKeyword(f)) = &d.from;
                let w = WriteStmt::Delete {
                    alias: alias_of(&f[0].relation),
                    using: d.using.as_deref().unwrap_or(&[]),
                    selection: d.selection.as_ref(),
                };
                (bind_write(&w, &t, &key, &local)?, Some(t), None)
            }
            Statement::Truncate(_) => {
                let t = known.ok_or_else(missing)?;
                let w = WriteStmt::Delete {
                    alias: None,
                    using: &[],
                    selection: None,
                };
                (bind_write(&w, &t, &key, &local)?, Some(t), None)
            }
            Statement::Drop { if_exists, .. } => {
                steps.push(Step::Drop {
                    slot,
                    if_exists: *if_exists,
                    sql,
                });
                tables.remove(&key);
                continue;
            }
            _ => unreachable!("checked by target()"),
        };
        let mut program = program;
        crate::collate::apply(&mut program)?;
        let program = crate::optimizer::optimize(program);
        if let Some(info) = info {
            tables.insert(key.clone(), info);
        }
        steps.push(Step::Write {
            slot,
            create,
            program,
            sql,
        });
    }
    // The query's result.
    let result = match &m.query {
        Some(q) => {
            let local = Catalog {
                tables: &tables,
                ..*cat
            };
            let mut p = crate::binder::bind(q, &local)?;
            crate::collate::apply(&mut p)?;
            Some(crate::optimizer::optimize(p))
        }
        None => None,
    };
    let cpp = crate::codegen::generate_script(name, &slots, &steps, result.as_ref())?;
    let mut plan = String::new();
    for s in &steps {
        match s {
            Step::Write { program, sql, .. } => {
                plan += &format!("-- {sql}\n{}", program.explain());
            }
            Step::Drop { sql, .. } => plan += &format!("-- {sql}\n"),
        }
    }
    if let Some(p) = &result {
        plan += &format!("-- result\n{}", p.explain());
    }
    // The tables as the script leaves them, for the queries reading them.
    let exported = keys
        .iter()
        .filter_map(|k| {
            let t = tables.get(k)?;
            Some((
                k.clone(),
                TableInfo {
                    slot: None,
                    defaults: vec![],
                    ..t.clone()
                },
            ))
        })
        .collect();
    Ok(Compiled {
        cpp,
        schema: result.as_ref().map_or(
            Schema {
                cols: vec![],
                order: vec![],
            },
            |p| p.schema(),
        ),
        plan,
        tables: exported,
    })
}

fn file_format_of(path: &str) -> Format {
    file_format(path).unwrap_or(Format::Parquet)
}

fn last_part(n: &ast::ObjectName) -> String {
    n.0.last()
        .map(|p| p.as_ident().map_or(p.to_string(), |i| i.value.clone()))
        .unwrap_or_default()
}

fn alias_of(f: &TableFactor) -> Option<String> {
    match f {
        TableFactor::Table { alias: Some(a), .. } => Some(a.name.value.clone()),
        _ => None,
    }
}

/// The columns of a table file that exists when the query compiles. Columns
/// may hold NULL, but for REQUIRED columns of a Parquet file (written for a
/// NOT NULL constraint).
fn file_schema(cat: &Catalog, path: &str, format: Format) -> R<Schema> {
    let full = cat.root.join(path);
    if format == Format::Parquet {
        let (s, required) = crate::parquet::schema_required(&full)?;
        let cols = s
            .cols
            .into_iter()
            .zip(required)
            .map(|(c, r)| Col {
                name: c.name,
                ty: Ty::new(c.ty.base, !r),
            })
            .collect();
        return Ok(Schema {
            cols,
            order: vec![],
        });
    }
    let empty = BTreeMap::new();
    let plain = Catalog {
        tables: &empty,
        ..*cat
    };
    let sql = format!("SELECT * FROM '{}'", path.replace('\'', "''"));
    let stmts = sqlparser::parser::Parser::parse_sql(&crate::dialect::CastqlDialect, &sql)
        .map_err(|e| e.to_string())?;
    let Some(Statement::Query(q)) = stmts.into_iter().next() else {
        return Err(format!("internal: {sql}"));
    };
    let p = crate::binder::bind(&q, &plain)?;
    let out = p.root.output();
    let cols = p
        .names
        .iter()
        .zip(&out)
        .map(|(n, c)| Col {
            name: n.clone(),
            ty: Ty::new(p.ty(*c).storable().base, true),
        })
        .collect();
    Ok(Schema {
        cols,
        order: vec![],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::parse_model_attach;

    fn first(sql: &str) -> Statement {
        sqlparser::parser::Parser::parse_sql(&crate::dialect::CastqlDialect, sql)
            .unwrap()
            .remove(0)
    }

    #[test]
    fn targets() {
        let key = |sql: &str| target(&first(sql)).map(|r| ref_key(&r));
        assert_eq!(key("CREATE TABLE T AS SELECT 1").unwrap(), "t");
        assert_eq!(
            key("INSERT INTO 'data/x.csv' VALUES (1)").unwrap(),
            "'data/x.csv"
        );
        assert_eq!(key("UPDATE './x.parquet' SET a = 1").unwrap(), "'x.parquet");
        assert_eq!(key("DELETE FROM t WHERE a").unwrap(), "t");
        assert_eq!(key("TRUNCATE t").unwrap(), "t");
        assert_eq!(key("DROP TABLE IF EXISTS t").unwrap(), "t");
        for bad in [
            "CREATE VIEW v AS SELECT 1",
            "CREATE TEMPORARY TABLE t (a INT)",
            "CREATE TABLE t (a INT, PRIMARY KEY (a))",
            "INSERT OR REPLACE INTO t VALUES (1)",
            "INSERT INTO t VALUES (1) RETURNING a",
            "DROP TABLE a, b",
        ] {
            assert!(key(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn formats() {
        assert_eq!(file_format("a/b.CSV").unwrap(), Format::Csv);
        assert_eq!(file_format("b.parquet").unwrap(), Format::Parquet);
        assert!(file_format("b.json").is_err());
    }

    #[test]
    fn scripts() {
        let m = parse_model_attach("CREATE TABLE t AS SELECT 1 AS a; INSERT INTO t VALUES (2)")
            .unwrap();
        assert!(m.query.is_none());
        assert_eq!(m.script.len(), 2);
        let m = parse_model_attach("INSERT INTO t VALUES (2); SELECT * FROM t").unwrap();
        assert!(m.query.is_some());
        assert_eq!(m.script.len(), 1);
        assert!(parse_model_attach("SELECT 1; INSERT INTO t VALUES (2)").is_err());
        assert!(parse_model_attach("INSERT INTO t VALUES (2); ATTACH 'x.db'; SELECT 1").is_err());
    }
}
