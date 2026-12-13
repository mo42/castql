//! Project discovery and the query dependency graph.
//!
//! Layout (dbt-like):
//!
//! ```text
//! project/
//!   queries/**/*.sql   one SELECT (or script) per file; the file stem is the query name
//!   seeds/*.csv       static input tables (CSV or Parquet), referenced by
//!   seeds/*.parquet   file stem
//!   target/           build artifacts (generated C++, binaries, outputs)
//! ```
//!
//! Without a `queries/` (or `models/`) directory, the `*.sql` files directly inside the
//! project root are the queries. A query references another query (or a seed)
//! simply by using its name as a table: `SELECT * FROM orders`. A quoted path
//! such as `FROM 'data/raw.csv'` or `FROM 'data/events.parquet'` reads a file
//! relative to the project root (see source.rs).
//!
//! A query may also be a script (see dml.rs): `CREATE TABLE`, `INSERT`,
//! `UPDATE`, `DELETE`, `DROP TABLE` and `TRUNCATE` statements, run in order,
//! optionally followed by the SELECT that is the query's result. A table is
//! a file (`target/out/<name>.parquet`, or the file a quoted path names);
//! one query writes it, and queries reading it run after that query.

use sqlparser::ast::{self, ObjectName, Query, SetExpr, Statement, TableFactor, TableWithJoins};
use sqlparser::parser::Parser;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

pub struct Model {
    pub path: PathBuf,
    /// The query's result, if any (a script need not have one).
    pub query: Option<Box<Query>>,
    /// The statements writing tables, run before the query.
    pub script: Vec<Statement>,
    /// Databases attached by `ATTACH` statements before the query.
    pub attach: Vec<crate::source::Attach>,
    /// Names of the queries this query reads from.
    pub deps: BTreeSet<String>,
}

pub struct Project {
    pub root: PathBuf,
    pub models: BTreeMap<String, Model>,
    /// Seed name -> path relative to the project root.
    pub seeds: BTreeMap<String, PathBuf>,
    /// The tables scripts write, by key (`name_key` / `path_key`).
    pub tables: BTreeMap<String, Table>,
}

/// A table a script writes.
pub struct Table {
    /// The query whose script writes it.
    pub owner: String,
    /// As first written in the SQL.
    pub name: String,
    /// The file, relative to the project root.
    pub path: String,
    pub format: crate::source::Format,
}

/// The key of table name `n` (names are case-insensitive).
pub fn name_key(n: &str) -> String {
    n.to_lowercase()
}

/// The key of a table given as a quoted file path.
pub fn path_key(p: &str) -> String {
    format!("'{}", p.strip_prefix("./").unwrap_or(p))
}

/// The key of a table reference.
pub fn ref_key(r: &TableRef) -> String {
    match r {
        TableRef::Name(n) => name_key(n),
        TableRef::Path(p) => path_key(p),
    }
}

/// How a table name in a FROM clause is to be interpreted.
pub enum TableRef {
    Name(String),
    Path(String),
}

pub fn table_ref(name: &ObjectName) -> TableRef {
    if name.0.len() == 1 {
        if let Some(ident) = name.0[0].as_ident() {
            if ident.quote_style == Some('\'') || crate::source::names_source(&ident.value) {
                return TableRef::Path(ident.value.clone());
            }
        }
    }
    TableRef::Name(
        name.0
            .iter()
            .map(|p| match p.as_ident() {
                Some(i) => i.value.clone(),
                None => p.to_string(),
            })
            .collect::<Vec<_>>()
            .join("."),
    )
}

/// Looks a name up in a map: exact match first, then case-insensitive.
pub fn lookup<'a, V>(map: &'a BTreeMap<String, V>, name: &str) -> Option<(&'a String, &'a V)> {
    map.get_key_value(name)
        .or_else(|| map.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)))
}

#[cfg(test)]
pub fn parse_model(sql: &str) -> Result<Box<Query>, String> {
    parse_model_attach(sql).map(|m| m.query.unwrap())
}

/// A parsed query file.
pub struct Parsed {
    pub query: Option<Box<Query>>,
    pub script: Vec<Statement>,
    pub attach: Vec<crate::source::Attach>,
}

/// A query: `ATTACH` statements, then script statements (see dml.rs), then
/// at most one SELECT query (at least one statement in all).
pub fn parse_model_attach(sql: &str) -> Result<Parsed, String> {
    let sql = crate::dialect::rewrite_frame_exclude(sql);
    let mut stmts =
        Parser::parse_sql(&crate::dialect::CastqlDialect, &sql).map_err(|e| e.to_string())?;
    let mut attach: Vec<crate::source::Attach> = vec![];
    while stmts.len() > 1 {
        match stmts.remove(0) {
            Statement::AttachDuckDBDatabase {
                if_not_exists,
                database_path,
                database_alias,
                attach_options,
                ..
            } => {
                let ty = attach_options.iter().find_map(|o| match o {
                    sqlparser::ast::AttachDuckDBDatabaseOption::Type(t) => Some(t.value.clone()),
                    _ => None,
                });
                let a = crate::source::Attach::new(
                    &database_path.value,
                    database_alias.as_ref().map(|a| a.value.as_str()),
                    ty.as_deref(),
                )?;
                if let Some(old) = attach
                    .iter()
                    .find(|o| o.alias.eq_ignore_ascii_case(&a.alias))
                {
                    if !if_not_exists || *old != a {
                        return Err(format!(
                            "Binder Error: Failed to attach database: database with name \"{}\" already exists",
                            a.alias
                        ));
                    }
                    continue;
                }
                attach.push(a);
            }
            other => {
                stmts.insert(0, other);
                break;
            }
        }
    }
    if stmts.is_empty() {
        return Err("a query file needs a SELECT query or a statement writing a table".into());
    }
    let mut query = None;
    if matches!(stmts.last(), Some(Statement::Query(_))) {
        let Some(Statement::Query(mut q)) = stmts.pop() else {
            unreachable!()
        };
        crate::dialect::rewrite_json_aggs(&mut q);
        query = Some(q);
    }
    for s in &stmts {
        if let Statement::AttachDuckDBDatabase { .. } = s {
            return Err("ATTACH statements come first in a query file".into());
        }
        if let Statement::Query(_) = s {
            return Err("a SELECT query must be the last statement of its file".into());
        }
        crate::dml::target(s)?;
    }
    Ok(Parsed {
        query,
        script: stmts,
        attach,
    })
}

fn list_files(
    dir: &Path,
    ext: &str,
    recursive: bool,
    out: &mut Vec<PathBuf>,
) -> Result<(), String> {
    let entries = std::fs::read_dir(dir).map_err(|e| format!("{}: {}", dir.display(), e))?;
    for entry in entries {
        let path = entry.map_err(|e| e.to_string())?.path();
        let hidden = path
            .file_name()
            .map_or(false, |n| n.to_string_lossy().starts_with('.'));
        if hidden {
            continue;
        }
        if path.is_dir() {
            if recursive {
                list_files(&path, ext, true, out)?;
            }
        } else if path
            .extension()
            .map_or(false, |e| e.eq_ignore_ascii_case(ext))
        {
            out.push(path);
        }
    }
    Ok(())
}

impl Project {
    pub fn load(root: &Path) -> Result<Project, String> {
        let root = root
            .canonicalize()
            .map_err(|e| format!("{}: {}", root.display(), e))?;
        let mut sql_files = vec![];
        // `queries/` (or, in older projects, `models/`), else the root.
        let dir = ["queries", "models"]
            .iter()
            .map(|d| root.join(d))
            .find(|d| d.is_dir());
        if let Some(dir) = dir {
            list_files(&dir, "sql", true, &mut sql_files)?;
        } else {
            list_files(&root, "sql", false, &mut sql_files)?;
        }
        sql_files.sort();

        let mut seeds: BTreeMap<String, PathBuf> = BTreeMap::new();
        let seeds_dir = root.join("seeds");
        if seeds_dir.is_dir() {
            let mut files = vec![];
            for f in crate::source::Format::ALL {
                for ext in f.extensions() {
                    list_files(&seeds_dir, ext, false, &mut files)?;
                }
            }
            files.sort();
            for p in files {
                let name = p.file_stem().unwrap().to_string_lossy().to_string();
                let rel = p.strip_prefix(&root).unwrap().to_path_buf();
                if let Some((_, other)) = lookup(&seeds, &name) {
                    return Err(format!(
                        "duplicate seed name `{name}`: {} and {}",
                        other.display(),
                        rel.display()
                    ));
                }
                seeds.insert(name, rel);
            }
        }

        let mut models = BTreeMap::new();
        let mut parsed: Vec<(String, PathBuf, Parsed)> = vec![];
        for path in sql_files {
            let name = path.file_stem().unwrap().to_string_lossy().to_string();
            let rel = path.strip_prefix(&root).unwrap_or(&path).to_path_buf();
            if let Some((_, other, _)) = parsed
                .iter()
                .find(|(n, _, _)| n.eq_ignore_ascii_case(&name))
            {
                return Err(format!(
                    "duplicate query name `{}`: {} and {}",
                    name,
                    other.display(),
                    rel.display()
                ));
            }
            let sql =
                std::fs::read_to_string(&path).map_err(|e| format!("{}: {}", rel.display(), e))?;
            let m = parse_model_attach(&sql).map_err(|e| format!("{}: {}", rel.display(), e))?;
            parsed.push((name, rel, m));
        }
        let names: BTreeMap<String, ()> = parsed.iter().map(|(n, _, _)| (n.clone(), ())).collect();
        // The tables scripts write, and who writes them.
        let mut tables: BTreeMap<String, Table> = BTreeMap::new();
        for (name, path, m) in &parsed {
            for s in &m.script {
                let r = crate::dml::target(s)?;
                let key = ref_key(&r);
                if let Some(t) = tables.get(&key) {
                    if &t.owner != name {
                        return Err(format!(
                            "{}: table `{}` is also written by query `{}`: one query file writes a table",
                            path.display(),
                            t.name,
                            t.owner
                        ));
                    }
                    continue;
                }
                let (tname, file, format) = match &r {
                    TableRef::Name(n) => {
                        if n.contains('.') {
                            return Err(format!(
                                "{}: cannot write `{n}`: tables are files (a name or a quoted path)",
                                path.display()
                            ));
                        }
                        if let Some((k, _)) = lookup(&names, n) {
                            return Err(format!(
                                "{}: table `{n}` has the name of query `{k}`",
                                path.display()
                            ));
                        }
                        if let Some((_, p)) = lookup(&seeds, n) {
                            return Err(format!(
                                "{}: table `{n}` has the name of seed {}; to change the file, write to '{}'",
                                path.display(),
                                p.display(),
                                p.display()
                            ));
                        }
                        (
                            n.clone(),
                            format!("{}/{n}.parquet", crate::driver::OUT_DIR),
                            crate::source::Format::Parquet,
                        )
                    }
                    TableRef::Path(p) => {
                        let f = crate::dml::file_format(p)
                            .map_err(|e| format!("{}: {e}", path.display()))?;
                        (p.clone(), p.strip_prefix("./").unwrap_or(p).to_string(), f)
                    }
                };
                tables.insert(
                    key,
                    Table {
                        owner: name.clone(),
                        name: tname,
                        path: file,
                        format,
                    },
                );
            }
        }
        for (name, path, m) in parsed {
            let mut refs = BTreeSet::new();
            if let Some(q) = &m.query {
                collect_query(q, &mut vec![], &mut refs);
            }
            for s in &m.script {
                collect_stmt(s, &mut refs);
            }
            let mut deps = BTreeSet::new();
            for r in &refs {
                if let Some((k, _)) = lookup(&names, r) {
                    deps.insert(k.clone());
                }
                let key = if r.starts_with('\'') {
                    r.clone()
                } else {
                    name_key(r)
                };
                if let Some(t) = tables.get(&key) {
                    if t.owner != name {
                        deps.insert(t.owner.clone());
                    }
                }
            }
            models.insert(
                name.clone(),
                Model {
                    path,
                    query: m.query,
                    script: m.script,
                    attach: m.attach,
                    deps,
                },
            );
        }
        Ok(Project {
            root,
            models,
            seeds,
            tables,
        })
    }

    /// Whether other queries read this query's output, which is then written
    /// as Parquet (fast to read back) rather than CSV.
    pub fn is_upstream(&self, name: &str) -> bool {
        self.models.values().any(|m| m.deps.contains(name))
    }

    /// The file a query's output is written to, relative to the target
    /// output directory.
    pub fn output_file(&self, name: &str) -> String {
        if self.is_upstream(name) {
            format!("{name}.parquet")
        } else {
            format!("{name}.csv")
        }
    }

    /// Returns the queries to process in dependency order: the selected queries
    /// (all if `select` is empty) plus everything they transitively depend on.
    /// Fails with the offending path if the dependency graph has a cycle.
    pub fn execution_order(&self, select: &[String]) -> Result<Vec<String>, String> {
        let deps: BTreeMap<&str, Vec<&str>> = self
            .models
            .iter()
            .map(|(n, m)| (n.as_str(), m.deps.iter().map(|d| d.as_str()).collect()))
            .collect();
        let full = topo_sort(&deps)?;
        if select.is_empty() {
            return Ok(full);
        }
        let mut wanted = HashSet::new();
        let mut stack = vec![];
        for s in select {
            let (name, _) =
                lookup(&self.models, s).ok_or_else(|| format!("unknown query `{s}`"))?;
            stack.push(name.as_str());
        }
        while let Some(n) = stack.pop() {
            if wanted.insert(n.to_string()) {
                stack.extend(deps[n].iter().copied());
            }
        }
        Ok(full.into_iter().filter(|n| wanted.contains(n)).collect())
    }
}

/// Topological sort (dependencies first) with cycle detection. Output order is
/// deterministic: among independent queries, alphabetical.
pub fn topo_sort(deps: &BTreeMap<&str, Vec<&str>>) -> Result<Vec<String>, String> {
    #[derive(Clone, Copy, PartialEq)]
    enum Mark {
        Visiting,
        Done,
    }
    fn visit<'a>(
        n: &'a str,
        deps: &BTreeMap<&'a str, Vec<&'a str>>,
        marks: &mut HashMap<&'a str, Mark>,
        path: &mut Vec<&'a str>,
        out: &mut Vec<String>,
    ) -> Result<(), String> {
        match marks.get(n) {
            Some(Mark::Done) => return Ok(()),
            Some(Mark::Visiting) => {
                let start = path.iter().position(|p| *p == n).unwrap();
                let mut cycle: Vec<&str> = path[start..].to_vec();
                cycle.push(n);
                return Err(format!("dependency cycle detected: {}", cycle.join(" -> ")));
            }
            None => {}
        }
        marks.insert(n, Mark::Visiting);
        path.push(n);
        let mut ds = deps.get(n).cloned().unwrap_or_default();
        ds.sort();
        for d in ds {
            visit(d, deps, marks, path, out)?;
        }
        path.pop();
        marks.insert(n, Mark::Done);
        out.push(n.to_string());
        Ok(())
    }
    let mut marks = HashMap::new();
    let mut out = vec![];
    for n in deps.keys() {
        visit(n, deps, &mut marks, &mut vec![], &mut out)?;
    }
    Ok(out)
}

/// Groups an execution order into waves; all queries of a wave only depend on
/// queries of earlier waves and can therefore run in parallel.
pub fn waves(order: &[String], project: &Project) -> Vec<Vec<String>> {
    let mut level: HashMap<&str, usize> = HashMap::new();
    let mut out: Vec<Vec<String>> = vec![];
    for n in order {
        let l = project.models[n]
            .deps
            .iter()
            .filter_map(|d| level.get(d.as_str()))
            .map(|l| l + 1)
            .max()
            .unwrap_or(0);
        level.insert(n, l);
        if out.len() <= l {
            out.resize(l + 1, vec![]);
        }
        out[l].push(n.clone());
    }
    out
}

/// Collects the tables a script statement reads (see `collect_query`).
fn collect_stmt(s: &Statement, out: &mut BTreeSet<String>) {
    match s {
        Statement::CreateTable(c) => {
            if let Some(q) = &c.query {
                collect_query(q, &mut vec![], out);
            }
            for col in &c.columns {
                collect_exprs(col, &mut vec![], out);
            }
        }
        Statement::Insert(i) => {
            if let Some(q) = &i.source {
                collect_query(q, &mut vec![], out);
            }
        }
        Statement::Update(u) => {
            if let Some(
                ast::UpdateTableFromKind::BeforeSet(f) | ast::UpdateTableFromKind::AfterSet(f),
            ) = &u.from
            {
                for t in f {
                    collect_twj(t, &mut vec![], out);
                }
            }
            collect_exprs(&u.assignments, &mut vec![], out);
            collect_exprs(&u.selection, &mut vec![], out);
        }
        Statement::Delete(d) => {
            for t in d.using.iter().flatten() {
                collect_twj(t, &mut vec![], out);
            }
            collect_exprs(&d.selection, &mut vec![], out);
        }
        _ => {}
    }
}

/// Collects all table names referenced by a query that are not CTE names.
fn collect_query(q: &Query, ctes: &mut Vec<String>, out: &mut BTreeSet<String>) {
    let depth = ctes.len();
    if let Some(with) = &q.with {
        for cte in &with.cte_tables {
            if with.recursive {
                ctes.push(cte.alias.name.value.clone());
            }
            collect_query(&cte.query, ctes, out);
            if !with.recursive {
                ctes.push(cte.alias.name.value.clone());
            }
        }
    }
    collect_set_expr(&q.body, ctes, out);
    ctes.truncate(depth);
}

fn collect_set_expr(body: &SetExpr, ctes: &mut Vec<String>, out: &mut BTreeSet<String>) {
    match body {
        SetExpr::Select(s) => {
            for twj in &s.from {
                collect_twj(twj, ctes, out);
            }
            collect_expr_subqueries(s, ctes, out);
        }
        SetExpr::Query(q) => collect_query(q, ctes, out),
        SetExpr::SetOperation { left, right, .. } => {
            collect_set_expr(left, ctes, out);
            collect_set_expr(right, ctes, out);
        }
        _ => {}
    }
}

/// Subqueries in the expressions of one SELECT (WHERE, select list, ON, ...).
/// Queries nested deeper are reached through `collect_query`, which keeps
/// CTE scoping intact.
fn collect_expr_subqueries(s: &ast::Select, ctes: &mut Vec<String>, out: &mut BTreeSet<String>) {
    collect_exprs(s, ctes, out)
}

/// Subqueries in the expressions of an AST node (not inside its queries).
fn collect_exprs<T: sqlparser::ast::Visit>(
    s: &T,
    ctes: &mut Vec<String>,
    out: &mut BTreeSet<String>,
) {
    use sqlparser::ast::Visitor;
    use std::ops::ControlFlow;
    struct V<'a> {
        depth: usize,
        ctes: &'a mut Vec<String>,
        out: &'a mut BTreeSet<String>,
    }
    impl Visitor for V<'_> {
        type Break = ();
        fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            self.depth += 1;
            ControlFlow::Continue(())
        }
        fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            self.depth -= 1;
            ControlFlow::Continue(())
        }
        fn pre_visit_expr(&mut self, e: &ast::Expr) -> ControlFlow<()> {
            use ast::Expr::*;
            if self.depth == 0 {
                if let Subquery(q)
                | Exists { subquery: q, .. }
                | In {
                    target: ast::InTarget::Subquery(q),
                    ..
                } = e
                {
                    collect_query(q, self.ctes, self.out);
                }
            }
            ControlFlow::Continue(())
        }
    }
    let _ = s.visit(&mut V {
        depth: 0,
        ctes,
        out,
    });
}

fn collect_twj(twj: &TableWithJoins, ctes: &mut Vec<String>, out: &mut BTreeSet<String>) {
    collect_factor(&twj.relation, ctes, out);
    for j in &twj.joins {
        collect_factor(&j.relation, ctes, out);
    }
}

fn collect_factor(f: &TableFactor, ctes: &mut Vec<String>, out: &mut BTreeSet<String>) {
    match f {
        TableFactor::Table { name, args, .. } => match table_ref(name) {
            TableRef::Name(n) => {
                if !ctes.iter().any(|c| c.eq_ignore_ascii_case(&n)) {
                    out.insert(n);
                }
            }
            // A file a script writes.
            TableRef::Path(p) if args.is_none() => {
                out.insert(path_key(&p));
            }
            TableRef::Path(_) => {}
        },
        TableFactor::Derived { subquery, .. } => collect_query(subquery, ctes, out),
        TableFactor::NestedJoin {
            table_with_joins, ..
        } => collect_twj(table_with_joins, ctes, out),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph<'a>(edges: &[(&'a str, &[&'a str])]) -> BTreeMap<&'a str, Vec<&'a str>> {
        edges.iter().map(|(n, d)| (*n, d.to_vec())).collect()
    }

    #[test]
    fn orders_dependencies_first() {
        let g = graph(&[("c", &["b"]), ("b", &["a"]), ("a", &[]), ("d", &["a", "c"])]);
        assert_eq!(topo_sort(&g).unwrap(), vec!["a", "b", "c", "d"]);
    }

    #[test]
    fn detects_cycles() {
        let g = graph(&[("a", &["b"]), ("b", &["c"]), ("c", &["a"])]);
        let err = topo_sort(&g).unwrap_err();
        assert_eq!(err, "dependency cycle detected: a -> b -> c -> a");
        let g = graph(&[("a", &["a"])]);
        assert_eq!(
            topo_sort(&g).unwrap_err(),
            "dependency cycle detected: a -> a"
        );
    }

    #[test]
    fn cte_names_shadow_models() {
        let q = parse_model(
            "WITH orders AS (SELECT * FROM raw_orders) \
             SELECT * FROM orders JOIN customers USING (id) \
             JOIN (SELECT * FROM 'x.csv') t ON true \
             WHERE id IN (SELECT id FROM vip) AND EXISTS ( \
               WITH vip AS (SELECT 1) SELECT * FROM vip, orders2)",
        )
        .unwrap();
        let mut refs = BTreeSet::new();
        collect_query(&q, &mut vec![], &mut refs);
        assert_eq!(
            refs.into_iter().collect::<Vec<_>>(),
            vec!["'x.csv", "customers", "orders2", "raw_orders", "vip"]
        );
    }
}
