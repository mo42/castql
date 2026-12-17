//! Jinja templating of query files (with minijinja).
//!
//! A query file is rendered twice:
//!
//! - **Parse** (`Mode::Parse`, `execute` is false): when the project loads,
//!   to find `ref()` calls (the dependencies) and `config()` values. Nothing
//!   is known about other queries yet: `adapter.get_columns_in_relation`
//!   returns no columns.
//! - **Compile** (`Mode::Compile`, `execute` is true): in dependency order,
//!   with the schemas of the queries it reads. This is the SQL that is
//!   compiled (and written to `target/compiled/`).
//!
//! Macros: the `{% macro %}` (and `{% test %}`) blocks of the macro files are
//! prepended to every template as a prelude that renders nothing, so that
//! macros can call each other in any order. Each macro is also reachable
//! through a global function of its name, which implements
//! `return()`: the prelude defines it under a private name. Errors are
//! reported at the line of the file they come from.

use minijinja::value::{Enumerator, Kwargs, Object, ObjectRepr, Rest, Value};
use minijinja::{Environment, Error, ErrorKind, State};
use serde_json::{Map, Value as Json};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// The private name of macro `name` in the prelude.
const MACRO_PREFIX: &str = "__castql_m_";

/// Whether a file needs rendering at all.
pub fn is_template(src: &str) -> bool {
    src.contains("{{") || src.contains("{%") || src.contains("{#")
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Parse,
    Compile,
    /// Compile, for an incremental model's run on top of its previous
    /// output: `is_incremental()` is true.
    Incremental,
}

/// A macro block of a macro file.
#[derive(Debug)]
struct Block {
    /// The name it is called by (`test_<name>` for a `{% test %}` block).
    name: String,
    /// The block, renamed to its private name.
    text: String,
    /// Its first line in the file (1-based).
    line: usize,
}

/// The tag starting at `src[i..]` (which starts with `{%`): its keyword, and
/// the index just past its `%}`.
fn tag_at(src: &str, i: usize) -> Option<(&str, usize)> {
    let end = src[i..].find("%}")? + i + 2;
    let inner = src[i + 2..end - 2]
        .trim_start_matches(['-', '+'])
        .trim_start();
    let kw_len = inner
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(inner.len());
    Some((&inner[..kw_len], end))
}

/// Extracts the `{% macro %}` and `{% test %}` blocks of a macro file;
/// everything else in it is ignored (`{% materialization %}` blocks are
/// skipped).
fn extract_blocks(src: &str) -> Result<Vec<Block>, String> {
    let mut blocks = vec![];
    let mut i = 0;
    let line_of = |pos: usize| src[..pos].matches('\n').count() + 1;
    while let Some(off) = src[i..].find('{') {
        let start = i + off;
        let rest = &src[start..];
        if rest.starts_with("{#") {
            i = rest.find("#}").map_or(src.len(), |e| start + e + 2);
            continue;
        }
        if !rest.starts_with("{%") {
            i = start + 1;
            continue;
        }
        let Some((kw, after)) = tag_at(src, start) else {
            return Err(format!("line {}: unclosed tag", line_of(start)));
        };
        let (open, close) = match kw {
            "macro" => ("macro", "endmacro"),
            "test" => ("test", "endtest"),
            "materialization" => ("materialization", "endmaterialization"),
            _ => {
                i = after;
                continue;
            }
        };
        // The matching end tag (macros may nest; raw blocks are skipped).
        let mut depth = 1;
        let mut j = after;
        let mut end = None;
        while let Some(off) = src[j..].find("{%") {
            let p = j + off;
            let Some((k, a)) = tag_at(src, p) else { break };
            match k {
                "raw" => {
                    j = src[a..]
                        .find("endraw")
                        .and_then(|e| src[a + e..].find("%}").map(|c| a + e + c + 2))
                        .unwrap_or(src.len());
                    continue;
                }
                k if k == open => depth += 1,
                k if k == close => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some((p, a));
                        break;
                    }
                }
                _ => {}
            }
            j = a;
        }
        let Some((end_tag, end)) = end else {
            return Err(format!(
                "line {}: `{{% {open} %}}` without `{{% {close} %}}`",
                line_of(start)
            ));
        };
        i = end;
        if open == "materialization" {
            continue;
        }
        // Rename: `{% macro name(` -> `{% macro __castql_m_name(`.
        let head = &src[start..after];
        let kw_pos = head.find(open).unwrap();
        let name_start = kw_pos
            + open.len()
            + head[kw_pos + open.len()..]
                .find(|c: char| !c.is_whitespace())
                .unwrap_or(0);
        let name_len = head[name_start..]
            .find(|c: char| !(c.is_alphanumeric() || c == '_'))
            .unwrap_or(head.len() - name_start);
        let bare = &head[name_start..name_start + name_len];
        if bare.is_empty() {
            return Err(format!("line {}: macro without a name", line_of(start)));
        }
        let name = if open == "test" {
            format!("test_{bare}")
        } else {
            bare.to_string()
        };
        let mut text = String::new();
        text.push_str(&head[..kw_pos]);
        text.push_str("macro ");
        text.push_str(MACRO_PREFIX);
        text.push_str(&name);
        text.push_str(&head[name_start + name_len..]);
        text.push_str(&src[after..end_tag]);
        let end_head = &src[end_tag..end];
        text.push_str(&end_head.replacen(close, "endmacro", 1));
        blocks.push(Block {
            name,
            text,
            line: line_of(start),
        });
    }
    Ok(blocks)
}

/// The file name builtin macros are reported in.
const BUILTIN_FILE: &str = "<castql builtin macros>";

/// Where the lines of the prelude come from.
struct Segment {
    file: String,
    /// The block's first line in its file.
    file_line: usize,
    /// The block's first line in the prelude.
    start: usize,
}

/// The namespace of the builtin macros (`dbt.dateadd`, see
/// builtin_macros.rs): the name projects and packages call them by.
pub const CORE_NAMESPACE: &str = "dbt";

/// Which macros each package defines, and how `adapter.dispatch` searches
/// them: shared by everything that calls macros.
#[derive(Debug, Default)]
pub struct MacroTable {
    /// (package, macro name).
    defined: BTreeSet<(String, String)>,
    /// The root project's name.
    root: String,
    /// dbt_project.yml's `dispatch:` search orders, by namespace.
    dispatch: BTreeMap<String, Vec<String>>,
}

impl MacroTable {
    fn has(&self, package: &str, name: &str) -> bool {
        self.defined
            .contains(&(package.to_string(), name.to_string()))
    }

    /// The package an unqualified call to `name` resolves to, from a macro
    /// of `current` (none at the top level): that package first, then the
    /// root project, then the builtin macros.
    fn resolve(&self, current: Option<&str>, name: &str) -> Option<String> {
        let order = current
            .into_iter()
            .chain([self.root.as_str(), CORE_NAMESPACE]);
        for p in order {
            if self.has(p, name) {
                return Some(p.to_string());
            }
        }
        None
    }

    /// `adapter.dispatch(name, namespace)`: the first `duckdb__name` or
    /// `default__name` in the namespace's search order.
    fn dispatch(
        &self,
        current: Option<&str>,
        name: &str,
        namespace: Option<&str>,
    ) -> Option<(String, String)> {
        let order: Vec<String> = match namespace {
            Some(ns) => match self.dispatch.get(ns) {
                Some(o) => o.clone(),
                None if ns == CORE_NAMESPACE => vec![self.root.clone(), CORE_NAMESPACE.into()],
                None => vec![ns.to_string()],
            },
            None => current
                .into_iter()
                .map(String::from)
                .chain([self.root.clone(), CORE_NAMESPACE.into()])
                .collect(),
        };
        for p in &order {
            for prefix in ["duckdb__", "default__"] {
                let m = format!("{prefix}{name}");
                if self.has(p, &m) {
                    return Some((p.clone(), m));
                }
            }
        }
        None
    }
}

/// The private name a macro is defined under in the prelude.
fn private_name(package: &str, name: &str) -> String {
    // A project named after its folder may have any characters: keep the
    // name an identifier, and distinct (`a-b` and `a_b`).
    let mut pkg = String::new();
    for c in package.chars() {
        match c {
            c if c.is_ascii_alphanumeric() => pkg.push(c),
            '_' => pkg.push_str("_u"),
            c => pkg.push_str(&format!("_{:x}_", c as u32)),
        }
    }
    format!("{MACRO_PREFIX}{pkg}__{name}")
}

/// A file of macros: its package, its name in messages, and its text.
pub struct MacroFile {
    pub package: String,
    pub file: String,
    pub text: String,
}

/// The macros of a project and its packages.
#[derive(Default)]
pub struct Macros {
    prelude: String,
    /// Lines in the prelude before a template's first line.
    prelude_lines: usize,
    segments: Vec<Segment>,
    table: Arc<MacroTable>,
    /// The packages (namespaces), the root project's and `dbt` included.
    packages: Vec<String>,
}

impl Macros {
    /// Loads the macros of the `.sql` files under `dirs` (relative to
    /// `base`) as package `package`.
    pub fn read_dir(
        base: &Path,
        package: &str,
        dirs: &[PathBuf],
        shown: &Path,
    ) -> Result<Vec<MacroFile>, String> {
        let mut files = vec![];
        for d in dirs {
            let dir = base.join(d);
            if dir.is_dir() {
                collect_sql(&dir, &mut files)?;
            }
        }
        files.sort();
        let mut out = vec![];
        for f in files {
            let rel = shown
                .join(f.strip_prefix(base).unwrap_or(&f))
                .display()
                .to_string();
            let rel = rel.strip_prefix("./").unwrap_or(&rel).to_string();
            let text = std::fs::read_to_string(&f).map_err(|e| format!("{rel}: {e}"))?;
            out.push(MacroFile {
                package: package.to_string(),
                file: rel,
                text,
            });
        }
        Ok(out)
    }

    /// Macros from files of the root project `root` and its packages, after
    /// the builtin ones.
    pub fn new(
        root: &str,
        files: Vec<MacroFile>,
        dispatch: BTreeMap<String, Vec<String>>,
    ) -> Result<Macros, String> {
        let mut all = vec![MacroFile {
            package: CORE_NAMESPACE.into(),
            file: BUILTIN_FILE.into(),
            text: crate::builtin_macros::source(),
        }];
        all.extend(files);
        let mut m = Macros::default();
        let mut table = MacroTable {
            root: root.to_string(),
            dispatch,
            ..Default::default()
        };
        let mut seen: BTreeMap<(String, String), String> = BTreeMap::new();
        let mut line = 1;
        for f in &all {
            if !m.packages.contains(&f.package) {
                m.packages.push(f.package.clone());
            }
            let blocks = extract_blocks(&f.text).map_err(|e| format!("{}: {e}", f.file))?;
            for b in blocks {
                let key = (f.package.clone(), b.name.clone());
                if let Some(other) = seen.insert(key.clone(), f.file.clone()) {
                    return Err(format!(
                        "two macros are named `{}`: in {other} and {}",
                        b.name, f.file
                    ));
                }
                m.segments.push(Segment {
                    file: f.file.clone(),
                    file_line: b.line,
                    start: line,
                });
                line += b.text.matches('\n').count();
                let text = b.text.replacen(
                    &format!("{MACRO_PREFIX}{}", b.name),
                    &private_name(&f.package, &b.name),
                    1,
                );
                m.prelude.push_str(&mutable_literals(&text));
                table.defined.insert(key);
            }
        }
        if !m.packages.iter().any(|p| p == root) {
            m.packages.push(root.to_string());
        }
        // The macros, recorded for calls from scopes that do not see them
        // (`{% call %}` blocks in macros). Then the template starts on a
        // line of its own (shared only with the end of this comment), so its
        // line numbers are easy to map back.
        m.prelude
            .push_str(&format!("{{{{ {CAPTURE_FN}() }}}}{{#\n#}}"));
        m.prelude_lines = line;
        m.table = Arc::new(table);
        Ok(m)
    }

    /// Whether package `package` (or, if none, the root project or the
    /// builtin namespace)
    /// defines macro `name`.
    pub fn has(&self, package: Option<&str>, name: &str) -> bool {
        match package {
            Some(p) => self.table.has(p, name),
            None => self.table.resolve(None, name).is_some(),
        }
    }

    /// Maps a line of a rendered template (prelude + `file`) to its source.
    fn locate(&self, file: &str, line: usize) -> (String, usize) {
        if line > self.prelude_lines {
            return (file.to_string(), line - self.prelude_lines);
        }
        match self.segments.iter().rev().find(|s| s.start <= line) {
            Some(s) => (s.file.clone(), s.file_line + line - s.start),
            None => (file.to_string(), 1),
        }
    }
}

fn collect_sql(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for e in entries {
        let p = e.map_err(|e| e.to_string())?.path();
        if p.file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with('.'))
        {
            continue;
        }
        if p.is_dir() {
            collect_sql(&p, out)?;
        } else if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("sql")) {
            out.push(p);
        }
    }
    Ok(())
}

/// What a render found out.
#[derive(Default, Debug, Clone)]
pub struct Capture {
    /// The names `ref()` was called with, in call order.
    pub refs: Vec<String>,
    /// The values given to `config()`.
    pub config: Map<String, Json>,
    /// The `source()` tables used, as (source, table).
    pub sources: Vec<(String, String)>,
    /// The databases (aliases) the sources used are in.
    pub databases: Vec<String>,
    /// Whether it ran queries (`run_query`, `statement`) when compiled: it
    /// is compiled again when it runs, after what it reads.
    pub queried: bool,
}

/// Runs a query for a template when it is compiled (see driver.rs).
pub type QueryRunner = Arc<dyn Fn(&str) -> Result<crate::duckdb::QueryTable, String> + Send + Sync>;

/// A value of a query result, typed by its DuckDB type id.
fn result_value(ty: i32, v: &Option<String>) -> Value {
    let Some(v) = v else {
        return Value::from(());
    };
    match ty {
        1 => Value::from(v == "true"),
        2..=9 | 16 | 32 => v
            .parse::<i64>()
            .map(Value::from)
            .unwrap_or_else(|_| Value::from(v.clone())),
        10 | 11 | 19 => v
            .parse::<f64>()
            .map(Value::from)
            .unwrap_or_else(|_| Value::from(v.clone())),
        _ => Value::from(v.clone()),
    }
}

/// A query result as templates expect it (an agate-like table): rows, `columns` with
/// `.values()`, `column_names`.
#[derive(Debug)]
struct ResultTable {
    columns: Vec<String>,
    rows: Vec<Value>,
    /// Each column's values.
    values: Vec<Vec<Value>>,
}

impl ResultTable {
    fn new(t: &crate::duckdb::QueryTable) -> ResultTable {
        let mut values = vec![vec![]; t.columns.len()];
        let rows = t
            .rows
            .iter()
            .map(|r| {
                let vals: Vec<Value> = r
                    .iter()
                    .zip(&t.types)
                    .map(|(v, ty)| result_value(*ty, v))
                    .collect();
                for (j, v) in vals.iter().enumerate() {
                    values[j].push(v.clone());
                }
                Value::from_object(ResultRow {
                    names: t.columns.clone(),
                    values: vals,
                })
            })
            .collect();
        ResultTable {
            columns: t.columns.clone(),
            rows,
            values,
        }
    }

    fn column(&self, j: usize) -> Value {
        Value::from_object(ResultColumn {
            name: self.columns[j].clone(),
            values: self.values[j].clone(),
        })
    }
}

impl Object for ResultTable {
    fn repr(self: &Arc<Self>) -> ObjectRepr {
        ObjectRepr::Seq
    }

    fn get_value(self: &Arc<Self>, key: &Value) -> Option<Value> {
        if let Some(i) = key.as_i64() {
            let i = if i < 0 { self.rows.len() as i64 + i } else { i };
            return self.rows.get(usize::try_from(i).ok()?).cloned();
        }
        match key.as_str()? {
            "rows" => Some(Value::from(self.rows.clone())),
            "column_names" => Some(Value::from(self.columns.clone())),
            "columns" => Some(Value::from_object(ResultColumns(self.clone()))),
            _ => None,
        }
    }

    fn enumerate(self: &Arc<Self>) -> Enumerator {
        Enumerator::Seq(self.rows.len())
    }

    fn call_method(
        self: &Arc<Self>,
        _: &mut State<'_, '_>,
        method: &str,
        _: &[Value],
    ) -> Result<Value, Error> {
        match method {
            "print_table" => Ok(Value::from(())),
            _ => Err(Error::from(ErrorKind::UnknownMethod)),
        }
    }
}

/// A table's columns: by position or name.
#[derive(Debug)]
struct ResultColumns(Arc<ResultTable>);

impl Object for ResultColumns {
    fn repr(self: &Arc<Self>) -> ObjectRepr {
        ObjectRepr::Seq
    }

    fn get_value(self: &Arc<Self>, key: &Value) -> Option<Value> {
        let t = &self.0;
        if let Some(i) = key.as_i64() {
            let i = if i < 0 { t.columns.len() as i64 + i } else { i };
            let i = usize::try_from(i).ok().filter(|i| *i < t.columns.len())?;
            return Some(t.column(i));
        }
        let name = key.as_str()?;
        t.columns
            .iter()
            .position(|c| c == name)
            .map(|j| t.column(j))
    }

    fn enumerate(self: &Arc<Self>) -> Enumerator {
        Enumerator::Seq(self.0.columns.len())
    }
}

#[derive(Debug)]
struct ResultColumn {
    name: String,
    values: Vec<Value>,
}

impl Object for ResultColumn {
    fn get_value(self: &Arc<Self>, key: &Value) -> Option<Value> {
        match key.as_str()? {
            "name" => Some(Value::from(self.name.clone())),
            _ => None,
        }
    }

    fn call_method(
        self: &Arc<Self>,
        _: &mut State<'_, '_>,
        method: &str,
        _: &[Value],
    ) -> Result<Value, Error> {
        match method {
            "values" | "values_distinct" => Ok(Value::from(self.values.clone())),
            _ => Err(Error::from(ErrorKind::UnknownMethod)),
        }
    }
}

/// What runs a statement's query (None when parsing).
type RunFn = Arc<dyn Fn(&str) -> Result<Option<crate::duckdb::QueryTable>, Error> + Send + Sync>;

/// The `statement` call block: runs the block's SQL, and keeps the
/// result for `load_result(name)` with `fetch_result=True`.
struct StatementFn {
    results: Arc<Mutex<BTreeMap<String, Value>>>,
    run: RunFn,
}

impl fmt::Debug for StatementFn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("statement")
    }
}

impl Object for StatementFn {
    fn call(self: &Arc<Self>, state: &mut State<'_, '_>, args: &[Value]) -> Result<Value, Error> {
        let (name, kwargs): (Option<String>, Kwargs) = minijinja::value::from_args(args)?;
        let caller: Value = kwargs.get("caller")?;
        let fetch: Option<bool> = kwargs.get("fetch_result")?;
        let _: Option<Value> = kwargs.get("auto_begin")?;
        let _: Option<Value> = kwargs.get("language")?;
        let sql = caller.call(state, &[])?.to_string();
        if let Some(t) = (self.run)(&sql)? {
            let table = Arc::new(ResultTable::new(&t));
            if let Some(n) = name.filter(|_| fetch.unwrap_or(false)) {
                let mut m = BTreeMap::new();
                m.insert("data".to_string(), Value::from(table.rows.clone()));
                m.insert("table".to_string(), Value::from_dyn_object(table));
                m.insert("response".to_string(), Value::from("OK"));
                self.results.lock().unwrap().insert(n, Value::from(m));
            }
        }
        Ok(Value::from(""))
    }
}

/// A row: by position or column name.
#[derive(Debug)]
struct ResultRow {
    names: Vec<String>,
    values: Vec<Value>,
}

impl Object for ResultRow {
    fn repr(self: &Arc<Self>) -> ObjectRepr {
        ObjectRepr::Seq
    }

    fn get_value(self: &Arc<Self>, key: &Value) -> Option<Value> {
        if let Some(i) = key.as_i64() {
            let i = if i < 0 {
                self.values.len() as i64 + i
            } else {
                i
            };
            return self.values.get(usize::try_from(i).ok()?).cloned();
        }
        let name = key.as_str()?;
        let j = self.names.iter().position(|n| n == name)?;
        Some(self.values[j].clone())
    }

    fn enumerate(self: &Arc<Self>) -> Enumerator {
        Enumerator::Seq(self.values.len())
    }
}

/// What a renderer knows about the project.
pub struct Settings {
    pub project_name: String,
    /// Values for `var()`.
    pub vars: Map<String, Json>,
    /// Values for `var()` in each installed package's models.
    pub package_vars: BTreeMap<String, Map<String, Json>>,
    pub target: crate::project_config::Target,
    pub sources: BTreeMap<(String, String), crate::project_config::SourceTable>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            project_name: "castql".into(),
            vars: Map::new(),
            package_vars: BTreeMap::new(),
            target: crate::project_config::Target::default_target(),
            sources: BTreeMap::new(),
        }
    }
}

#[derive(Debug)]
pub struct Rendered {
    pub sql: String,
    pub capture: Capture,
}

/// A relation, as `ref()` and `this` give it: renders as the quoted name
/// the binder resolves.
#[derive(Debug, Clone)]
struct Relation {
    name: String,
    /// How it appears in SQL.
    sql: String,
    schema: String,
    database: String,
}

impl Relation {
    /// A query or seed, found by its name.
    fn named(name: &str) -> Relation {
        let (database, schema) = TARGET_PATH.with(|t| t.borrow().clone());
        Relation {
            name: name.to_string(),
            sql: format!("\"{}\"", name.replace('"', "\"\"")),
            schema,
            database,
        }
    }

    /// Its fully qualified name (`relation.render()`): castql finds the
    /// project's queries and seeds by name, but templates expect
    /// `"dev"."main"."orders"`.
    fn qualified_name(&self) -> String {
        let q = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
        if self.sql == q(&self.name) {
            format!(
                "{}.{}.{}",
                q(&self.database),
                q(&self.schema),
                q(&self.name)
            )
        } else {
            self.sql.clone()
        }
    }
}

impl fmt::Display for Relation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.sql)
    }
}

impl Object for Relation {
    // A mapping, as templates expect (some check
    // `obj.get('metadata').get('type')`); rendered as SQL.
    fn repr(self: &Arc<Self>) -> ObjectRepr {
        ObjectRepr::Map
    }

    fn get_value(self: &Arc<Self>, key: &Value) -> Option<Value> {
        Some(match key.as_str()? {
            "name" | "identifier" | "table" => Value::from(self.name.clone()),
            "schema" => Value::from(self.schema.clone()),
            "database" => Value::from(self.database.clone()),
            "type" => Value::from("table"),
            "is_cte" => Value::from(false),
            "is_table" => Value::from(true),
            "is_view" => Value::from(false),
            "metadata" => jv(serde_json::json!({"type": "DuckDBRelation"})),
            "path" => jv(serde_json::json!({
                "database": self.database,
                "schema": self.schema,
                "identifier": self.name,
            })),
            _ => return None,
        })
    }

    fn enumerate(self: &Arc<Self>) -> Enumerator {
        Enumerator::Str(&["database", "schema", "identifier", "type", "metadata"])
    }

    fn call_method(
        self: &Arc<Self>,
        _: &mut State<'_, '_>,
        method: &str,
        _: &[Value],
    ) -> Result<Value, Error> {
        match method {
            "render" => Ok(Value::from(self.qualified_name())),
            // Qualifying parts are ignored: relations are found by name.
            "include" | "quote" | "incorporate" => Ok(Value::from_object((**self).clone())),
            _ => Err(Error::from(ErrorKind::UnknownMethod)),
        }
    }

    fn render(self: &Arc<Self>, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// `api`: `api.Column` and `api.Relation`.
#[derive(Debug)]
struct Api {
    /// The target's database and schema: a relation in them is named by
    /// its identifier alone (models and seeds are found by name).
    database: String,
    schema: String,
}

impl Object for Api {
    fn get_value(self: &Arc<Self>, key: &Value) -> Option<Value> {
        match key.as_str()? {
            "Column" => Some(Value::from_object(ApiColumn)),
            "Relation" => Some(Value::from_object(ApiRelation {
                database: self.database.clone(),
                schema: self.schema.clone(),
            })),
            _ => None,
        }
    }
}

/// A column, as warehouse adapters describe them.
fn column_value(name: &str, dtype: &str) -> Value {
    Value::from_object(Column {
        name: name.to_string(),
        dtype: dtype.to_string(),
    })
}

/// `Column`: what `adapter.get_columns_in_relation` returns.
#[derive(Debug)]
struct Column {
    name: String,
    dtype: String,
}

impl Column {
    fn base(&self) -> String {
        let t = self.dtype.to_ascii_uppercase();
        t.split('(').next().unwrap_or("").trim().to_string()
    }

    fn is_string(&self) -> bool {
        matches!(
            self.base().as_str(),
            "VARCHAR" | "TEXT" | "STRING" | "CHAR" | "BPCHAR" | "CHARACTER VARYING" | "CHARACTER"
        )
    }

    fn is_integer(&self) -> bool {
        matches!(
            self.base().as_str(),
            "TINYINT"
                | "SMALLINT"
                | "INTEGER"
                | "INT"
                | "BIGINT"
                | "HUGEINT"
                | "UTINYINT"
                | "USMALLINT"
                | "UINTEGER"
                | "UBIGINT"
                | "UHUGEINT"
        )
    }

    fn is_float(&self) -> bool {
        matches!(
            self.base().as_str(),
            "FLOAT" | "REAL" | "DOUBLE" | "FLOAT4" | "FLOAT8"
        )
    }

    fn is_numeric(&self) -> bool {
        matches!(self.base().as_str(), "DECIMAL" | "NUMERIC")
    }
}

impl Object for Column {
    fn repr(self: &Arc<Self>) -> ObjectRepr {
        ObjectRepr::Map
    }

    fn get_value(self: &Arc<Self>, key: &Value) -> Option<Value> {
        Some(match key.as_str()? {
            "name" | "column" => Value::from(self.name.clone()),
            "quoted" => Value::from(format!("\"{}\"", self.name.replace('"', "\"\""))),
            "dtype" | "data_type" => Value::from(self.dtype.clone()),
            "char_size" | "numeric_precision" | "numeric_scale" => Value::from(()),
            _ => return None,
        })
    }

    fn enumerate(self: &Arc<Self>) -> Enumerator {
        Enumerator::Str(&["name", "column", "quoted", "dtype", "data_type"])
    }

    fn call_method(
        self: &Arc<Self>,
        _: &mut State<'_, '_>,
        method: &str,
        _args: &[Value],
    ) -> Result<Value, Error> {
        Ok(match method {
            "is_string" => Value::from(self.is_string()),
            "is_integer" => Value::from(self.is_integer()),
            "is_float" => Value::from(self.is_float()),
            "is_numeric" => Value::from(self.is_numeric()),
            "is_number" => Value::from(self.is_integer() || self.is_float() || self.is_numeric()),
            // DuckDB's VARCHAR has no length: a fixed string_size.
            "string_size" => {
                if !self.is_string() {
                    return Err(op_error(format!("{} is not a string column", self.name)));
                }
                Value::from(256)
            }
            "can_expand_to" => Value::from(false),
            _ => return Err(op_error(format!("Column.{method} is not supported"))),
        })
    }
}

#[derive(Debug)]
struct ApiColumn;

impl ApiColumn {
    /// `Column.translate_type` (DuckDB keeps the base labels).
    fn translate(t: &str) -> String {
        if t.eq_ignore_ascii_case("string") {
            "TEXT".into()
        } else {
            t.to_string()
        }
    }
}

impl Object for ApiColumn {
    fn call_method(
        self: &Arc<Self>,
        _: &mut State<'_, '_>,
        method: &str,
        args: &[Value],
    ) -> Result<Value, Error> {
        match method {
            "translate_type" => {
                let (t,): (String,) = minijinja::value::from_args(args)?;
                Ok(Value::from(ApiColumn::translate(&t)))
            }
            "create" => {
                let (name, t): (String, String) = minijinja::value::from_args(args)?;
                Ok(column_value(&name, &ApiColumn::translate(&t)))
            }
            "string_type" => {
                let (size,): (i64,) = minijinja::value::from_args(args)?;
                Ok(Value::from(format!("character varying({size})")))
            }
            "numeric_type" => {
                let (t, p, s): (String, Option<i64>, Option<i64>) =
                    minijinja::value::from_args(args)?;
                Ok(Value::from(match (p, s) {
                    (Some(p), Some(s)) => format!("{t}({p},{s})"),
                    _ => t,
                }))
            }
            _ => Err(op_error(format!("api.Column.{method} is not supported"))),
        }
    }
}

#[derive(Debug)]
struct ApiRelation {
    database: String,
    schema: String,
}

impl Object for ApiRelation {
    fn call_method(
        self: &Arc<Self>,
        _: &mut State<'_, '_>,
        method: &str,
        args: &[Value],
    ) -> Result<Value, Error> {
        match method {
            "create" => {
                let (kwargs,): (Kwargs,) = minijinja::value::from_args(args)?;
                let get = |k: &str| -> Result<Option<String>, Error> {
                    Ok(kwargs
                        .get::<Option<Value>>(k)?
                        .filter(|v| !v.is_none())
                        .map(|v| v.to_string()))
                };
                let database = get("database")?;
                let schema = get("schema")?;
                let identifier = get("identifier")?.unwrap_or_default();
                let _ = kwargs.get::<Option<Value>>("type")?;
                let _ = kwargs.get::<Option<Value>>("quote_policy")?;
                let q = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
                let local = database.as_deref().is_none_or(|d| d == self.database)
                    && schema.as_deref().is_none_or(|s| s == self.schema);
                let sql = if local {
                    q(&identifier)
                } else {
                    [
                        database.as_deref(),
                        schema.as_deref(),
                        Some(identifier.as_str()),
                    ]
                    .iter()
                    .flatten()
                    .map(|p| q(p))
                    .collect::<Vec<_>>()
                    .join(".")
                };
                Ok(Value::from_object(Relation {
                    name: identifier,
                    sql,
                    schema: schema.unwrap_or_else(|| self.schema.clone()),
                    database: database.unwrap_or_else(|| self.database.clone()),
                }))
            }
            "add_ephemeral_prefix" => {
                let (name,): (String,) = minijinja::value::from_args(args)?;
                Ok(Value::from(format!("__dbt__cte__{name}")))
            }
            _ => Err(op_error(format!("api.Relation.{method} is not supported"))),
        }
    }
}

/// `config`: called to set values, `config.get()` to read them.
#[derive(Debug)]
struct Config(Arc<Mutex<Capture>>, Map<String, Json>);

fn kwargs_json(kwargs: &Kwargs) -> Result<Map<String, Json>, Error> {
    let mut out = Map::new();
    let names: Vec<String> = kwargs.args().map(String::from).collect();
    for k in names {
        let v: Value = kwargs.get(&k)?;
        let j = serde_json::to_value(&v)
            .map_err(|e| Error::new(ErrorKind::InvalidOperation, e.to_string()))?;
        out.insert(k, j);
    }
    Ok(out)
}

impl Object for Config {
    fn call(self: &Arc<Self>, _: &mut State<'_, '_>, args: &[Value]) -> Result<Value, Error> {
        let (kwargs,): (Kwargs,) = minijinja::value::from_args(args)?;
        let values = kwargs_json(&kwargs)?;
        self.0.lock().unwrap().config.extend(values);
        Ok(Value::from(""))
    }

    fn call_method(
        self: &Arc<Self>,
        _: &mut State<'_, '_>,
        method: &str,
        args: &[Value],
    ) -> Result<Value, Error> {
        match method {
            "get" | "require" => {
                let (key, default): (String, Option<Value>) = minijinja::value::from_args(args)?;
                let found = self.0.lock().unwrap().config.get(&key).cloned();
                let found = found.or_else(|| self.1.get(&key).cloned());
                match found {
                    Some(v) => Ok(jv(&v)),
                    None if method == "require" => Err(Error::new(
                        ErrorKind::InvalidOperation,
                        format!("config `{key}` is required"),
                    )),
                    None => Ok(default.unwrap_or(Value::from(()))),
                }
            }
            _ => Err(Error::from(ErrorKind::UnknownMethod)),
        }
    }
}

/// `adapter`.
struct Adapter {
    table: Arc<MacroTable>,
    mode: Mode,
    /// Columns (name, type) of the relations the query reads.
    columns: BTreeMap<String, Vec<(String, String)>>,
    /// Whether a relation exists (None when parsing).
    exists: Option<ExistsFn>,
}

impl fmt::Debug for Adapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("adapter")
    }
}

type ExistsFn = Arc<dyn Fn(&Relation) -> Result<bool, Error> + Send + Sync>;

/// `load_relation(relation)` and `adapter.get_relation(...)`: the
/// relation if it exists, else none. Parsing, it exists.
fn load_relation(exists: &Option<ExistsFn>, rel: Relation) -> Result<Value, Error> {
    match exists {
        Some(f) if !f(&rel)? => Ok(Value::from(())),
        _ => Ok(Value::from_object(rel)),
    }
}

/// A relation from a Relation value (or one named by a string).
fn relation_of(v: &Value) -> Relation {
    match v.downcast_object_ref::<Relation>() {
        Some(r) => Relation {
            name: r.name.clone(),
            sql: r.sql.clone(),
            schema: r.schema.clone(),
            database: r.database.clone(),
        },
        None => Relation::named(&v.to_string()),
    }
}

impl Object for Adapter {
    fn call_method(
        self: &Arc<Self>,
        _: &mut State<'_, '_>,
        method: &str,
        args: &[Value],
    ) -> Result<Value, Error> {
        match method {
            "get_columns_in_relation" => {
                let (rel,): (Value,) = minijinja::value::from_args(args)?;
                if self.mode == Mode::Parse {
                    return Ok(Value::from(Vec::<Value>::new()));
                }
                let name = match rel.downcast_object_ref::<Relation>() {
                    Some(r) => r.name.clone(),
                    None => rel.to_string(),
                };
                let cols = self
                    .columns
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(&name))
                    .map(|(_, c)| c)
                    .ok_or_else(|| {
                        Error::new(
                            ErrorKind::InvalidOperation,
                            format!("the columns of `{name}` are not known here (only those of the queries this query reads)"),
                        )
                    })?;
                Ok(Value::from_iter(
                    cols.iter().map(|(n, t)| column_value(n, t)),
                ))
            }
            "quote" => {
                let (s,): (String,) = minijinja::value::from_args(args)?;
                Ok(Value::from(format!("\"{}\"", s.replace('"', "\"\""))))
            }
            "load_relation" => {
                let (rel,): (Value,) = minijinja::value::from_args(args)?;
                load_relation(&self.exists, relation_of(&rel))
            }
            "get_relation" => {
                let (database, schema, identifier, _): (
                    Option<String>,
                    Option<String>,
                    Option<String>,
                    Kwargs,
                ) = minijinja::value::from_args(args)?;
                let identifier = identifier.unwrap_or_default();
                let mut rel = Relation::named(&identifier);
                // A relation outside the project's queries and seeds.
                if let Some(s) = schema.filter(|s| !s.eq_ignore_ascii_case("main")) {
                    let q = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
                    rel.sql = match &database {
                        Some(d) => format!("{}.{}.{}", q(d), q(&s), q(&identifier)),
                        None => format!("{}.{}", q(&s), q(&identifier)),
                    };
                    rel.schema = s;
                }
                if let Some(d) = database {
                    rel.database = d;
                }
                load_relation(&self.exists, rel)
            }
            "dispatch" => {
                let (name, namespace, kwargs): (String, Option<String>, Kwargs) =
                    minijinja::value::from_args(args)?;
                let namespace = match namespace {
                    Some(n) => Some(n),
                    None => kwargs.get::<Option<String>>("macro_namespace")?,
                };
                kwargs.assert_all_used()?;
                let current = current_package();
                let Some((package, m)) =
                    self.table
                        .dispatch(current.as_deref(), &name, namespace.as_deref())
                else {
                    let ns = namespace.unwrap_or_else(|| self.table.root.clone());
                    return Err(op_error(format!(
                        "no implementation of `{name}` for duckdb in `{ns}` (no duckdb__{name} or default__{name})"
                    )));
                };
                Ok(Value::from_object(MacroFn {
                    table: self.table.clone(),
                    package: Some(package),
                    name: m,
                }))
            }
            "escape_sql_string" => {
                let (s,): (String,) = minijinja::value::from_args(args)?;
                Ok(Value::from(s.replace('\'', "''")))
            }
            "behavior" => Ok(Value::from(())),
            _ => Err(Error::new(
                ErrorKind::UnknownMethod,
                format!("adapter.{method} is not supported"),
            )),
        }
    }
}

/// The function `mutable_literals` wraps list and dict literals in.
const MUT_FN: &str = "__castql_mut";

/// Templates change lists and dicts (`{% do cols.append(c) %}`), which
/// minijinja's values do not allow. Lists and dicts assigned with
/// `{% set x = [...] %}` or `{% set x = {...} %}` are therefore made
/// mutable objects (see `MutList`, `MutMap`). The line numbers stay the
/// same.
fn mutable_literals(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    while let Some(off) = src[i..].find("{%") {
        let start = i + off;
        let Some(end_off) = src[start..].find("%}") else {
            break;
        };
        let end = start + end_off; // at `%}`
        out.push_str(&src[i..start]);
        let tag = &src[start..end];
        let body_start =
            start + 2 + tag[2..].len() - tag[2..].trim_start_matches(['-', '+']).trim_start().len();
        let body = &src[body_start..end];
        let mut done = false;
        if let Some(rest) = body.strip_prefix("set ") {
            if let Some(eq) = rest.find('=') {
                let lhs = &rest[..eq];
                let rhs = rest[eq + 1..].trim_start();
                let simple = !lhs.trim().is_empty()
                    && lhs
                        .trim()
                        .chars()
                        .all(|c| c.is_alphanumeric() || c == '_' || c == '.');
                if simple
                    && !rest[eq + 1..].starts_with('=')
                    && (rhs.starts_with('[') || rhs.starts_with('{'))
                {
                    // Keep a trailing `-` (whitespace control) outside.
                    let expr_end = body.trim_end().trim_end_matches('-').trim_end().len();
                    let rhs_start = body.len() - rhs.len();
                    out.push_str(&src[start..body_start + rhs_start]);
                    out.push_str(MUT_FN);
                    out.push('(');
                    out.push_str(&body[rhs_start..expr_end]);
                    out.push(')');
                    out.push_str(&body[expr_end..]);
                    out.push_str("%}");
                    done = true;
                }
            }
        }
        if !done {
            out.push_str(&src[start..end + 2]);
        }
        i = end + 2;
    }
    out.push_str(&src[i..]);
    out
}

/// A value stored into a mutable list or dict: a list literal in it becomes
/// mutable too, as in Python (`d.update({k: []})`, then
/// `d[k].append(x)`).
fn adopt(v: Value) -> Value {
    if v.downcast_object_ref::<Vec<Value>>().is_some() {
        make_mutable(v)
    } else {
        v
    }
}

fn make_mutable(v: Value) -> Value {
    match v.kind() {
        minijinja::value::ValueKind::Seq => Value::from_object(MutList(Mutex::new(
            v.try_iter().map(|i| i.collect()).unwrap_or_default(),
        ))),
        minijinja::value::ValueKind::Map => {
            let pairs = v
                .try_iter()
                .map(|keys| {
                    keys.map(|k| {
                        let val = v.get_item(&k).unwrap_or_default();
                        (k, val)
                    })
                    .collect()
                })
                .unwrap_or_default();
            Value::from_object(MutMap(Mutex::new(pairs)))
        }
        _ => v,
    }
}

/// A list that `append` and friends change.
#[derive(Debug)]
struct MutList(Mutex<Vec<Value>>);

impl Object for MutList {
    fn repr(self: &Arc<Self>) -> ObjectRepr {
        ObjectRepr::Seq
    }

    fn get_value(self: &Arc<Self>, key: &Value) -> Option<Value> {
        let items = self.0.lock().unwrap();
        let i = key.as_i64()?;
        let i = if i < 0 { items.len() as i64 + i } else { i };
        items.get(usize::try_from(i).ok()?).cloned()
    }

    fn enumerate(self: &Arc<Self>) -> Enumerator {
        Enumerator::Values(self.0.lock().unwrap().clone())
    }

    fn enumerator_len(self: &Arc<Self>) -> Option<usize> {
        Some(self.0.lock().unwrap().len())
    }

    fn call_method(
        self: &Arc<Self>,
        _: &mut State<'_, '_>,
        method: &str,
        args: &[Value],
    ) -> Result<Value, Error> {
        let mut items = self.0.lock().unwrap();
        match method {
            "append" => {
                let (v,): (Value,) = minijinja::value::from_args(args)?;
                items.push(adopt(v));
            }
            "extend" => {
                let (v,): (Value,) = minijinja::value::from_args(args)?;
                items.extend(v.try_iter()?);
            }
            "insert" => {
                let (i, v): (usize, Value) = minijinja::value::from_args(args)?;
                let i = i.min(items.len());
                items.insert(i, adopt(v));
            }
            "pop" => {
                let (i,): (Option<i64>,) = minijinja::value::from_args(args)?;
                let n = items.len() as i64;
                let i = i.map_or(n - 1, |i| if i < 0 { n + i } else { i });
                if i < 0 || i >= n {
                    return Err(op_error("pop index out of range"));
                }
                return Ok(items.remove(i as usize));
            }
            "remove" => {
                let (v,): (Value,) = minijinja::value::from_args(args)?;
                match items.iter().position(|x| x == &v) {
                    Some(p) => {
                        items.remove(p);
                    }
                    None => return Err(op_error("list.remove(x): x not in list")),
                }
            }
            "index" => {
                let (v,): (Value,) = minijinja::value::from_args(args)?;
                return items
                    .iter()
                    .position(|x| x == &v)
                    .map(Value::from)
                    .ok_or_else(|| op_error("list.index(x): x not in list"));
            }
            "count" => {
                let (v,): (Value,) = minijinja::value::from_args(args)?;
                return Ok(Value::from(items.iter().filter(|x| *x == &v).count()));
            }
            "reverse" => items.reverse(),
            "clear" => items.clear(),
            "copy" => return Ok(Value::from(items.clone())),
            _ => return Err(Error::from(ErrorKind::UnknownMethod)),
        }
        Ok(Value::from(()))
    }
}

/// A dict that `update` and friends change (in insertion order).
#[derive(Debug)]
struct MutMap(Mutex<Vec<(Value, Value)>>);

impl Object for MutMap {
    fn repr(self: &Arc<Self>) -> ObjectRepr {
        ObjectRepr::Map
    }

    fn get_value(self: &Arc<Self>, key: &Value) -> Option<Value> {
        let items = self.0.lock().unwrap();
        items.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    fn enumerate(self: &Arc<Self>) -> Enumerator {
        Enumerator::Values(
            self.0
                .lock()
                .unwrap()
                .iter()
                .map(|(k, _)| k.clone())
                .collect(),
        )
    }

    fn enumerator_len(self: &Arc<Self>) -> Option<usize> {
        Some(self.0.lock().unwrap().len())
    }

    fn call_method(
        self: &Arc<Self>,
        _: &mut State<'_, '_>,
        method: &str,
        args: &[Value],
    ) -> Result<Value, Error> {
        let mut items = self.0.lock().unwrap();
        let set = |items: &mut Vec<(Value, Value)>, k: Value, v: Value| match items
            .iter_mut()
            .find(|(x, _)| x == &k)
        {
            Some(slot) => slot.1 = adopt(v),
            None => items.push((k, adopt(v))),
        };
        match method {
            "update" => {
                let (other,): (Value,) = minijinja::value::from_args(args)?;
                for k in other.try_iter()? {
                    let v = other.get_item(&k)?;
                    set(&mut items, k, v);
                }
                Ok(Value::from(()))
            }
            "get" => {
                let (k, d): (Value, Option<Value>) = minijinja::value::from_args(args)?;
                Ok(items
                    .iter()
                    .find(|(x, _)| x == &k)
                    .map(|(_, v)| v.clone())
                    .unwrap_or(d.unwrap_or(Value::from(()))))
            }
            "setdefault" => {
                let (k, d): (Value, Option<Value>) = minijinja::value::from_args(args)?;
                if let Some((_, v)) = items.iter().find(|(x, _)| x == &k) {
                    return Ok(v.clone());
                }
                let d = adopt(d.unwrap_or(Value::from(())));
                items.push((k, d.clone()));
                Ok(d)
            }
            "pop" => {
                let (k, d): (Value, Option<Value>) = minijinja::value::from_args(args)?;
                match items.iter().position(|(x, _)| x == &k) {
                    Some(p) => Ok(items.remove(p).1),
                    None => d.ok_or_else(|| op_error(format!("dict.pop: no key {k}"))),
                }
            }
            "keys" => Ok(Value::from(
                items.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>(),
            )),
            "values" => Ok(Value::from(
                items.iter().map(|(_, v)| v.clone()).collect::<Vec<_>>(),
            )),
            "items" => Ok(Value::from(
                items
                    .iter()
                    .map(|(k, v)| Value::from(vec![k.clone(), v.clone()]))
                    .collect::<Vec<_>>(),
            )),
            "clear" => {
                items.clear();
                Ok(Value::from(()))
            }
            "copy" => Ok(Value::from_iter(items.iter().cloned())),
            _ => Err(Error::from(ErrorKind::UnknownMethod)),
        }
    }
}

/// A namespace of functions, such as `exceptions`.
#[derive(Debug)]
struct Namespace(BTreeMap<&'static str, Value>);

impl Object for Namespace {
    fn get_value(self: &Arc<Self>, key: &Value) -> Option<Value> {
        self.0.get(key.as_str()?).cloned()
    }

    fn enumerate(self: &Arc<Self>) -> Enumerator {
        Enumerator::Values(self.0.keys().map(|k| Value::from(*k)).collect())
    }

    fn call_method(
        self: &Arc<Self>,
        state: &mut State<'_, '_>,
        method: &str,
        args: &[Value],
    ) -> Result<Value, Error> {
        match self.0.get(method) {
            Some(f) => f.call(state, args),
            None => Err(Error::from(ErrorKind::UnknownMethod)),
        }
    }
}

thread_local! {
    /// One slot per macro call in progress, for `return()`.
    static RETURNS: RefCell<Vec<Option<Value>>> = const { RefCell::new(vec![]) };
    /// The package of each macro call in progress: where unqualified
    /// calls resolve first.
    static PACKAGES: RefCell<Vec<String>> = const { RefCell::new(vec![]) };
    /// The macros of the template being rendered, by private name (see
    /// `CAPTURE_FN`).
    static MACRO_VALUES: RefCell<BTreeMap<String, Value>> = const { RefCell::new(BTreeMap::new()) };
}

thread_local! {
    /// The target's database and schema, where the queries go.
    static TARGET_PATH: RefCell<(String, String)> =
        RefCell::new(("memory".into(), "main".into()));
    /// The render queried a relation that does not exist (yet).
    static MISSING: RefCell<Option<String>> = const { RefCell::new(None) };
    /// The refs the render reached, also when it failed.
    static REFS: RefCell<Vec<String>> = const { RefCell::new(vec![]) };
}

/// What the last render on this thread did, also when it failed: what it
/// queried that did not exist (the query is compiled again when that has
/// been built, see driver.rs), and the refs it reached. Taken once.
pub fn take_render_effects() -> (Option<String>, Vec<String>) {
    (
        MISSING.with(|m| m.borrow_mut().take()),
        REFS.with(|r| std::mem::take(&mut *r.borrow_mut())),
    )
}

/// Called at the end of the prelude: records its macros (see
/// `MACRO_VALUES`).
const CAPTURE_FN: &str = "__castql_capture";

/// The package of the macro being rendered, if any.
fn current_package() -> Option<String> {
    PACKAGES.with(|p| p.borrow().last().cloned())
}

/// Calls macro `name` of `package` (resolved as an unqualified call if
/// none), passing the arguments through.
fn call_macro(
    state: &mut State,
    table: &MacroTable,
    package: Option<&str>,
    name: &str,
    args: &[Value],
) -> Result<Value, Error> {
    let found = match package {
        Some(p) => table.has(p, name).then(|| p.to_string()),
        None => table.resolve(current_package().as_deref(), name),
    };
    let Some(package) = found else {
        let what = match package {
            Some(p) => format!("{p}.{name}"),
            None => name.to_string(),
        };
        return Err(Error::new(
            ErrorKind::UnknownFunction,
            format!("macro `{what}` is not defined here"),
        ));
    };
    let private = private_name(&package, name);
    let found = state
        .lookup(&private)
        .or_else(|| MACRO_VALUES.with(|m| m.borrow().get(&private).cloned()));
    let Some(m) = found else {
        return Err(Error::new(
            ErrorKind::UnknownFunction,
            format!("macro `{package}.{name}` is not defined here"),
        ));
    };
    RETURNS.with(|r| r.borrow_mut().push(None));
    PACKAGES.with(|p| p.borrow_mut().push(package));
    let result = m.call(state, args);
    PACKAGES.with(|p| p.borrow_mut().pop());
    let returned = RETURNS.with(|r| r.borrow_mut().pop().flatten());
    match returned {
        Some(v) => Ok(v),
        None => result,
    }
}

/// A value from anything serializable.
fn jv<T: serde::Serialize>(t: T) -> Value {
    Value::from(minijinja::value::Serde(t))
}

/// A macro as a callable value: passes its arguments (keyword arguments
/// included) through unchanged. Without a package, it resolves as an
/// unqualified call.
#[derive(Debug)]
struct MacroFn {
    table: Arc<MacroTable>,
    package: Option<String>,
    name: String,
}

impl Object for MacroFn {
    fn call(self: &Arc<Self>, state: &mut State<'_, '_>, args: &[Value]) -> Result<Value, Error> {
        call_macro(
            state,
            &self.table,
            self.package.as_deref(),
            &self.name,
            args,
        )
    }
}

/// A package's macros, as `package.macro` (`my_package.star`, `dbt.dateadd`).
#[derive(Debug)]
struct PackageNs {
    table: Arc<MacroTable>,
    package: String,
}

impl Object for PackageNs {
    fn get_value(self: &Arc<Self>, key: &Value) -> Option<Value> {
        let name = key.as_str()?;
        self.table.has(&self.package, name).then(|| {
            Value::from_object(MacroFn {
                table: self.table.clone(),
                package: Some(self.package.clone()),
                name: name.to_string(),
            })
        })
    }
}

fn op_error(msg: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidOperation, msg.into())
}

/// Renders query files.
pub struct Renderer {
    env: Environment<'static>,
    macros: Macros,
    vars: Map<String, Json>,
    package_vars: BTreeMap<String, Map<String, Json>>,
    project_name: String,
    target: crate::project_config::Target,
    sources: Arc<BTreeMap<(String, String), crate::project_config::SourceTable>>,
    run_started_at: String,
    invocation_id: String,
    /// Runs `run_query` and `statement` queries (set by the driver).
    runner: Mutex<Option<QueryRunner>>,
}

impl Renderer {
    /// The sources the property files declare.
    pub fn sources(&self) -> &BTreeMap<(String, String), crate::project_config::SourceTable> {
        &self.sources
    }

    /// The run's `invocation_id`.
    pub fn invocation_id(&self) -> &str {
        &self.invocation_id
    }

    /// Sets what runs the queries templates run when compiled.
    pub fn set_runner(&self, runner: QueryRunner) {
        *self.runner.lock().unwrap() = Some(runner);
    }

    pub fn new(macros: Macros, settings: Settings) -> Renderer {
        let Settings {
            project_name,
            vars,
            package_vars,
            target,
            sources,
        } = settings;
        let mut env = Environment::new();
        env.set_syntax(
            minijinja::syntax::SyntaxConfig::builder()
                .keep_trailing_newline(true)
                .build()
                .expect("default syntax"),
        );
        env.set_unknown_method_callback(minijinja_contrib::pycompat::unknown_method_callback);
        env.add_function("return", |v: Option<Value>| -> Result<Value, Error> {
            let v = v.unwrap_or(Value::from(()));
            let inside = RETURNS.with(|r| match r.borrow_mut().last_mut() {
                Some(slot) => {
                    *slot = Some(v);
                    true
                }
                None => false,
            });
            Err(op_error(if inside {
                "return"
            } else {
                "return() outside of a macro"
            }))
        });
        let table = macros.table.clone();
        env.add_function(CAPTURE_FN, move |state: &State| -> String {
            MACRO_VALUES.with(|m| {
                let mut m = m.borrow_mut();
                m.clear();
                for (p, n) in &table.defined {
                    let private = private_name(p, n);
                    if let Some(v) = state.lookup(&private) {
                        m.insert(private, v);
                    }
                }
            });
            String::new()
        });
        let names: BTreeSet<&String> = macros.table.defined.iter().map(|(_, n)| n).collect();
        for name in names {
            env.add_global(
                name.clone(),
                Value::from_object(MacroFn {
                    table: macros.table.clone(),
                    package: None,
                    name: name.clone(),
                }),
            );
        }
        for p in &macros.packages {
            env.add_global(
                p.clone(),
                Value::from_object(PackageNs {
                    table: macros.table.clone(),
                    package: p.clone(),
                }),
            );
        }
        env.add_function("tojson", |v: Value| -> Result<String, Error> {
            serde_json::to_string(&v).map_err(|e| op_error(e.to_string()))
        });
        env.add_function("fromjson", |s: String| -> Result<Value, Error> {
            let j: Json = serde_json::from_str(&s).map_err(|e| op_error(e.to_string()))?;
            Ok(jv(j))
        });
        env.add_function(MUT_FN, make_mutable);
        // A test's `where` config: the tested relation, filtered.
        env.add_function(
            "__castql_where",
            |rel: Value, cond: Option<String>| -> Result<Value, Error> {
                let Some(cond) = cond else { return Ok(rel) };
                let mut r = match rel.downcast_object_ref::<Relation>() {
                    Some(r) => r.clone(),
                    None => return Err(op_error("a test's model must be a ref() or source()")),
                };
                r.sql = format!("(select * from {} where {cond}) castql_filtered", r.sql);
                Ok(Value::from_object(r))
            },
        );
        env.add_function("set", |v: Value| -> Result<Value, Error> {
            let mut seen = vec![];
            for x in v.try_iter()? {
                if !seen.contains(&x) {
                    seen.push(x);
                }
            }
            Ok(Value::from(seen))
        });
        env.add_function("zip", |lists: Rest<Value>| -> Result<Value, Error> {
            let lists: Vec<Vec<Value>> = lists
                .iter()
                .map(|l| l.try_iter().map(|i| i.collect()))
                .collect::<Result<_, _>>()?;
            let n = lists.iter().map(|l| l.len()).min().unwrap_or(0);
            Ok(Value::from(
                (0..n)
                    .map(|i| Value::from(lists.iter().map(|l| l[i].clone()).collect::<Vec<_>>()))
                    .collect::<Vec<_>>(),
            ))
        });
        env.add_function("log", |msg: Value, info: Option<bool>| {
            if info.unwrap_or(false) {
                eprintln!("{msg}");
            }
            String::new()
        });
        env.add_function("print", |msg: Value| {
            eprintln!("{msg}");
            String::new()
        });
        env.add_function("env_var", env_var);
        env.add_function("is_incremental", || false);
        env.add_global(
            "exceptions",
            Value::from_object(Namespace(BTreeMap::from([
                (
                    "raise_compiler_error",
                    Value::from_function(|msg: String| -> Result<Value, Error> {
                        Err(op_error(msg))
                    }),
                ),
                (
                    "warn",
                    Value::from_function(|msg: String| {
                        eprintln!("warning: {msg}");
                        String::new()
                    }),
                ),
            ]))),
        );
        env.add_global(
            "flags",
            jv(serde_json::json!({"FULL_REFRESH": false, "WHICH": "run"})),
        );
        env.add_global("dbt_version", "1.9.0");
        env.add_global("target", jv(&target.fields));
        env.add_global(
            "api",
            Value::from_object(Api {
                database: target.database().to_string(),
                schema: target.schema().to_string(),
            }),
        );
        env.add_global("project_name", project_name.clone());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        Renderer {
            env,
            macros,
            vars,
            package_vars,
            project_name,
            target,
            sources: Arc::new(sources),
            run_started_at: crate::manifest::utc_timestamp(now.as_secs()),
            invocation_id: format!("{:016x}{:08x}", now.as_nanos() as u64, std::process::id()),
            runner: Mutex::new(None),
        }
    }

    /// Whether a macro of this name exists (builtin or the project's).
    pub fn has_macro(&self, package: Option<&str>, name: &str) -> bool {
        self.macros.has(package, name)
    }

    /// Renders the query file `path` (as it appears in messages) of query
    /// `name`. In compile mode, `columns` has the columns of the queries
    /// and seeds it reads.
    pub fn render(
        &self,
        path: &str,
        src: &str,
        name: &str,
        mode: Mode,
        columns: BTreeMap<String, Vec<(String, String)>>,
        base_config: &Map<String, Json>,
        package: Option<&str>,
    ) -> Result<Rendered, String> {
        let package = package.filter(|p| *p != self.project_name);
        let capture = Arc::new(Mutex::new(Capture::default()));
        let used = capture.clone();
        MISSING.with(|m| *m.borrow_mut() = None);
        REFS.with(|r| r.borrow_mut().clear());
        TARGET_PATH.with(|t| {
            *t.borrow_mut() = (
                self.target.database().to_string(),
                self.target.schema().to_string(),
            )
        });
        let sources = self.sources.clone();
        let target = self.target.clone();
        let source_fn = Value::from_function(move |s: String, t: String| -> Result<Value, Error> {
            let Some(table) = sources.get(&(s.clone(), t.clone())) else {
                return Err(op_error(format!(
                        "source('{s}', '{t}') is not declared (in the `sources:` of a YAML file next to the models)"
                    )));
            };
            let (sql, db) = table.relation(&target);
            let mut c = used.lock().unwrap();
            c.sources.push((s, t));
            if let Some(db) = &db {
                if !c.databases.contains(db) {
                    c.databases.push(db.clone());
                }
            }
            Ok(Value::from_object(Relation {
                name: table.identifier.clone(),
                sql,
                schema: table.schema.clone(),
                database: db.unwrap_or_else(|| target.database().to_string()),
            }))
        });
        let refs = capture.clone();
        let ref_fn = Value::from_function(
            move |a: String, b: Option<String>, kwargs: Kwargs| -> Result<Value, Error> {
                // ref('package', 'name'), ref('name', version=1).
                let _: Option<Value> = kwargs.get("version")?;
                let _: Option<Value> = kwargs.get("v")?;
                let name = b.unwrap_or(a);
                refs.lock().unwrap().refs.push(name.clone());
                REFS.with(|r| r.borrow_mut().push(name.clone()));
                Ok(Value::from_object(Relation::named(&name)))
            },
        );
        // A package's models see the package's vars.
        let vars = package
            .and_then(|p| self.package_vars.get(p))
            .unwrap_or(&self.vars)
            .clone();
        let var_fn = Value::from_function(
            move |key: String, default: Option<Value>| -> Result<Value, Error> {
                match vars.get(&key) {
                    Some(v) => Ok(jv(v)),
                    None => default.ok_or_else(|| {
                        op_error(format!("Required var '{key}' not found in config"))
                    }),
                }
            },
        );
        let execute = mode != Mode::Parse;
        let incremental = mode == Mode::Incremental;
        // Queries run when compiling (not when parsing).
        let runner = self.runner.lock().unwrap().clone();
        let exists_runner = runner.clone();
        let run = {
            let capture = capture.clone();
            move |sql: &str| -> Result<Option<crate::duckdb::QueryTable>, Error> {
                if !execute {
                    return Ok(None);
                }
                capture.lock().unwrap().queried = true;
                let Some(r) = &runner else {
                    return Err(op_error("run_query is not available here"));
                };
                r(sql).map(Some).map_err(|e| {
                    if e.contains("does not exist") {
                        MISSING.with(|m| *m.borrow_mut() = Some(e.clone()));
                    }
                    op_error(format!("run_query: {e}"))
                })
            }
        };
        let exists: Option<ExistsFn> = execute.then(|| {
            let runner = exists_runner;
            Arc::new(move |rel: &Relation| -> Result<bool, Error> {
                let Some(r) = &runner else {
                    return Err(op_error("load_relation is not available here"));
                };
                match r(&format!("SELECT 1 FROM {} LIMIT 0", rel.sql)) {
                    Ok(_) => Ok(true),
                    Err(e) if e.contains("does not exist") => {
                        MISSING.with(|m| {
                            *m.borrow_mut() = Some(format!("{} does not exist", rel.sql))
                        });
                        Ok(false)
                    }
                    Err(e) => Err(op_error(format!("load_relation: {e}"))),
                }
            }) as ExistsFn
        });
        let run_query = {
            let run = run.clone();
            Value::from_function(move |sql: String| -> Result<Value, Error> {
                Ok(match run(&sql)? {
                    Some(t) => Value::from_object(ResultTable::new(&t)),
                    None => Value::from(()),
                })
            })
        };
        // `{% call statement('name', fetch_result=True) %}…{% endcall %}`,
        // then `load_result('name')`.
        let results: Arc<Mutex<BTreeMap<String, Value>>> = Arc::default();
        let statement = Value::from_object(StatementFn {
            results: results.clone(),
            run: Arc::new(run),
        });
        let load_result = Value::from_function(move |name: String| -> Value {
            results
                .lock()
                .unwrap()
                .get(&name)
                .cloned()
                .unwrap_or_default()
        });
        let ctx = minijinja::context! {
            ref => ref_fn,
            source => source_fn,
            config => Value::from_object(Config(capture.clone(), base_config.clone())),
            var => var_fn,
            this => Value::from_object(Relation::named(name)),
            adapter => Value::from_object(Adapter {
                table: self.macros.table.clone(),
                mode,
                columns,
                exists: exists.clone(),
            }),
            load_relation => Value::from_function(move |rel: Value| load_relation(&exists, relation_of(&rel))),
            execute => execute,
            is_incremental => Value::from_function(move || incremental),
            run_query => run_query,
            statement => statement,
            load_result => load_result,
            // Materialization helpers: castql keeps failing rows
            // in files, and picks the incremental program when it runs.
            should_store_failures => Value::from_function(|| false),
            should_full_refresh => Value::from_function(|| false),
            run_started_at => self.run_started_at.clone(),
            invocation_id => self.invocation_id.clone(),
            model => jv(serde_json::json!({
                "name": name,
                "alias": name,
                "unique_id": format!("model.{}.{name}", package.unwrap_or(&self.project_name)),
                "package_name": package.unwrap_or(&self.project_name),
                "resource_type": "model",
                "path": path,
                "original_file_path": path,
            })),
        };
        let full = format!("{}{}", self.macros.prelude, mutable_literals(src));
        // In a package's model, unqualified macro calls find the package's
        // macros first.
        let depth = PACKAGES.with(|p| p.borrow().len());
        if let Some(p) = package {
            PACKAGES.with(|s| s.borrow_mut().push(p.to_string()));
        }
        let result = self
            .env
            .template_from_named_str(path, &full)
            .and_then(|t| t.render(ctx));
        PACKAGES.with(|p| p.borrow_mut().truncate(depth));
        let sql = result.map_err(|e| self.describe(path, &e))?;
        let capture = capture.lock().unwrap().clone();
        Ok(Rendered { sql, capture })
    }

    /// An error message with the file and line it comes from.
    fn describe(&self, path: &str, e: &Error) -> String {
        let msg = match e.detail() {
            Some(d) if e.kind() == ErrorKind::InvalidOperation => d.to_string(),
            Some(d) => format!("{}: {d}", e.kind()),
            None => e.kind().to_string(),
        };
        match e.line() {
            Some(line) => {
                let (file, line) = self.macros.locate(path, line);
                if file == path {
                    format!("line {line}: {msg}")
                } else {
                    format!("{msg} (in {file}, line {line})")
                }
            }
            None => msg,
        }
    }
}

/// The environment variables `env_var()` read (that were set), with their
/// values: what is resolved again when a program runs (see `env_template`).
static ENV_USED: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());

/// `env_var(name, default)`.
fn env_var(name: String, default: Option<String>) -> Result<String, Error> {
    match std::env::var(&name) {
        Ok(v) => {
            ENV_USED.lock().unwrap().insert(name, v.clone());
            Ok(v)
        }
        Err(_) => {
            default.ok_or_else(|| op_error(format!("Env var required but not provided: '{name}'")))
        }
    }
}

/// A connection string as the program resolves it when it runs: the
/// values `env_var()` gave become `${NAME}`, and `$` becomes `$$`. None if
/// no such value occurs in it.
pub fn env_template(s: &str) -> Option<String> {
    let used = ENV_USED.lock().unwrap();
    // The longest values first, so that one containing another wins.
    let mut vars: Vec<(&String, &String)> = used.iter().filter(|(_, v)| v.len() >= 3).collect();
    vars.sort_by_key(|(n, v)| (std::cmp::Reverse(v.len()), (*n).clone()));
    let mut out = String::new();
    let mut found = false;
    let mut i = 0;
    'outer: while i < s.len() {
        for (name, value) in &vars {
            if s[i..].starts_with(value.as_str()) {
                out += &format!("${{{name}}}");
                i += value.len();
                found = true;
                continue 'outer;
            }
        }
        let c = s[i..].chars().next().unwrap();
        if c == '$' {
            out.push('$');
        }
        out.push(c);
        i += c.len_utf8();
    }
    found.then_some(out)
}

/// A plan as shown in generated code: env_var() values as `${NAME}`.
pub fn scrub_plan(plan: &str) -> String {
    env_template(plan).unwrap_or_else(|| plan.to_string())
}

/// Text written to target/ (compiled SQL, messages), with the values of
/// secret environment variables (the `DBT_ENV_SECRET_` prefix, or a name
/// with PASSWORD, SECRET, TOKEN, …) shown as `${NAME}`.
pub fn scrub_secrets(text: &str) -> String {
    let used = ENV_USED.lock().unwrap();
    let mut out = text.to_string();
    let mut secrets: Vec<(&String, &String)> = used
        .iter()
        .filter(|(n, v)| {
            let n = n.to_ascii_uppercase();
            !v.is_empty()
                && (n.starts_with("DBT_ENV_SECRET")
                    || [
                        "PASSWORD",
                        "PASSWD",
                        "PWD",
                        "SECRET",
                        "TOKEN",
                        "API_KEY",
                        "PRIVATE_KEY",
                    ]
                    .iter()
                    .any(|k| n.contains(k))
                    || n.ends_with("_PW")
                    || n.ends_with("_PASS"))
        })
        .collect();
    secrets.sort_by_key(|(_, v)| std::cmp::Reverse(v.len()));
    for (name, value) in secrets {
        out = out.replace(value.as_str(), &format!("${{{name}}}"));
    }
    out
}

/// Renders a YAML file of the project (`dbt_project.yml`, `profiles.yml`,
/// property files) with what is offered there: `env_var()`, `var()`,
/// `target` (for property files) and `doc()` (descriptions are ignored).
pub fn render_config(
    text: &str,
    vars: &Map<String, Json>,
    target: Option<&crate::project_config::Target>,
) -> Result<String, String> {
    if !is_template(text) {
        return Ok(text.to_string());
    }
    let mut env = Environment::new();
    env.set_syntax(
        minijinja::syntax::SyntaxConfig::builder()
            .keep_trailing_newline(true)
            .build()
            .expect("default syntax"),
    );
    env.add_function("env_var", env_var);
    let vars = vars.clone();
    env.add_function(
        "var",
        move |key: String, default: Option<Value>| -> Result<Value, Error> {
            match vars.get(&key) {
                Some(v) => Ok(jv(v)),
                None => default
                    .ok_or_else(|| op_error(format!("Required var '{key}' not found in config"))),
            }
        },
    );
    env.add_function("doc", |_: Rest<Value>| String::new());
    if let Some(t) = target {
        env.add_global("target", jv(&t.fields));
    }
    env.render_str(text, ())
        .map_err(|e| match (e.line(), e.detail()) {
            (Some(l), Some(d)) => format!("line {l}: {d}"),
            (Some(l), None) => format!("line {l}: {}", e.kind()),
            _ => e.to_string(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn renderer(macros: &[(&str, &str)], vars: Json) -> Renderer {
        renderer_with(macros, &[], vars)
    }

    /// A renderer for project `shop`, with package macros (package, file,
    /// text) and `dispatch:` for utils_pkg searching shop first.
    fn renderer_with(
        macros: &[(&str, &str)],
        packages: &[(&str, &str, &str)],
        vars: Json,
    ) -> Renderer {
        let mut files: Vec<MacroFile> = macros
            .iter()
            .map(|(f, t)| MacroFile {
                package: "shop".into(),
                file: f.to_string(),
                text: t.to_string(),
            })
            .collect();
        files.extend(packages.iter().map(|(p, f, t)| MacroFile {
            package: p.to_string(),
            file: f.to_string(),
            text: t.to_string(),
        }));
        let Json::Object(vars) = vars else { panic!() };
        let settings = Settings {
            project_name: "shop".into(),
            vars,
            ..Settings::default()
        };
        let dispatch = BTreeMap::from([(
            "utils_pkg".to_string(),
            vec!["shop".to_string(), "utils_pkg".to_string()],
        )]);
        Renderer::new(Macros::new("shop", files, dispatch).unwrap(), settings)
    }

    #[test]
    fn packages_and_dispatch() {
        let utils = r#"{% macro star(x) %}{{ return(adapter.dispatch('star', 'utils_pkg')(x)) }}{% endmacro %}
{% macro default__star(x) %}{{ helper(x) }}{% endmacro %}
{% macro helper(x) %}utils:{{ x }}{% endmacro %}
{% macro both() %}from utils{% endmacro %}"#;
        let shop = r#"{% macro duckdb__star(x) %}shop:{{ utils_pkg.helper(x) }}{% endmacro %}
{% macro both() %}from shop{% endmacro %}"#;
        let r = renderer_with(
            &[("macros/m.sql", shop)],
            &[("utils_pkg", "u.sql", utils)],
            serde_json::json!({}),
        );
        let out = render(
            &r,
            "{{ utils_pkg.star('a') }}|{{ both() }}|{{ utils_pkg.both() }}",
        )
        .unwrap();
        // dispatch finds the root project's duckdb__star first.
        assert_eq!(out.sql, "shop:utils:a|from shop|from utils");
        // Package macros are not visible unqualified from the project.
        assert!(render(&r, "{{ helper(1) }}")
            .unwrap_err()
            .contains("helper"));
        // The builtin cross-database macros.
        let out = render(
            &r,
            "{{ dbt.dateadd('day', 1, 'd') }} {{ dbt.type_string() }}",
        )
        .unwrap();
        assert_eq!(
            out.sql.trim(),
            "(d + interval 1 day * cast(1 as bigint)) TEXT"
        );
    }

    fn render(r: &Renderer, src: &str) -> Result<Rendered, String> {
        r.render(
            "models/m.sql",
            src,
            "m",
            Mode::Compile,
            BTreeMap::new(),
            &Map::new(),
            None,
        )
    }

    #[test]
    fn env_templates() {
        std::env::set_var("CASTQL_TEST_PW", "s3cr$t");
        std::env::set_var("CASTQL_TEST_HOST", "db.example");
        env_var("CASTQL_TEST_PW".into(), None).unwrap();
        env_var("CASTQL_TEST_HOST".into(), None).unwrap();
        assert_eq!(
            env_template("host=db.example password=s3cr$t app=$x").unwrap(),
            "host=${CASTQL_TEST_HOST} password=${CASTQL_TEST_PW} app=$$x"
        );
        assert_eq!(env_template("host=other"), None);
        assert!(env_var("CASTQL_TEST_UNSET_X".into(), Some("d".into())).unwrap() == "d");
    }

    #[test]
    fn refs_config_and_vars() {
        let r = renderer(&[], serde_json::json!({"day": "2024-01-01"}));
        let out = render(
            &r,
            "{{ config(materialized='table', tags=['a']) }}\
             SELECT * FROM {{ ref('orders') }} JOIN {{ ref('pkg', 'items') }} USING (id)\n\
             WHERE d >= '{{ var(\"day\") }}' AND {{ var('n', 3) }} > 1 -- {{ this }}\n",
        )
        .unwrap();
        assert_eq!(
            out.sql,
            "SELECT * FROM \"orders\" JOIN \"items\" USING (id)\n\
             WHERE d >= '2024-01-01' AND 3 > 1 -- \"m\"\n"
        );
        assert_eq!(out.capture.refs, vec!["orders", "items"]);
        assert_eq!(out.capture.config["materialized"], "table");
        assert_eq!(out.capture.config["tags"], serde_json::json!(["a"]));
        let err = render(&r, "SELECT\n{{ var('missing') }}").unwrap_err();
        assert_eq!(err, "line 2: Required var 'missing' not found in config");
    }

    #[test]
    fn macros_call_each_other_and_return() {
        let r = renderer(
            &[
                (
                    "macros/a.sql",
                    "-- ignored text\n{% macro cents(col) -%}\n  ({{ col }} * {{ factor() }})\n{%- endmacro %}\n",
                ),
                (
                    "macros/b.sql",
                    "{% macro factor() %}{{ return(100) }}{% endmacro %}\n\
                     {% macro cols(prefix='c') %}{{ return([prefix ~ '1', prefix ~ '2']) }}{% endmacro %}\n\
                     {% test positive(model, column_name) %}SELECT * FROM {{ model }} WHERE {{ column_name }} <= 0{% endtest %}\n\
                     {% macro broken() %}\n{{ exceptions.raise_compiler_error('nope') }}\n{% endmacro %}",
                ),
            ],
            serde_json::json!({}),
        );
        let out = render(
            &r,
            "SELECT {{ cents('amount') }}, {{ cols(prefix='x') | join(', ') }}, {{ factor() + 1 }}",
        )
        .unwrap();
        assert_eq!(out.sql, "SELECT (amount * 100), x1, x2, 101");
        let out = render(&r, "{{ test_positive(ref('t'), 'v') }}").unwrap();
        assert_eq!(out.sql, "SELECT * FROM \"t\" WHERE v <= 0");
        let err = render(&r, "SELECT 1,\n{{ broken() }}").unwrap_err();
        assert_eq!(err, "nope (in macros/b.sql, line 5)");
        assert!(render(&r, "{{ return(1) }}").is_err());
    }

    #[test]
    fn parse_mode_has_no_columns() {
        let r = renderer(&[], serde_json::json!({}));
        let src = "SELECT {% for c in adapter.get_columns_in_relation(ref('t')) %}{{ c.name }} {% endfor %}{{ execute }}";
        let cols = BTreeMap::from([(
            "t".to_string(),
            vec![("a".to_string(), "INTEGER".to_string())],
        )]);
        let p = r
            .render(
                "m.sql",
                src,
                "m",
                Mode::Parse,
                BTreeMap::new(),
                &Map::new(),
                None,
            )
            .unwrap();
        assert_eq!(p.sql, "SELECT False");
        let c = r
            .render("m.sql", src, "m", Mode::Compile, cols, &Map::new(), None)
            .unwrap();
        assert_eq!(c.sql, "SELECT a True");
    }

    #[test]
    fn lists_and_dicts_change() {
        let r = renderer(
            &[(
                "macros/m.sql",
                "{% macro cols(xs) -%}\n{%- set out = [] -%}\n{%- for x in xs %}{% do out.append(x | upper) %}{% endfor -%}\n{{ return(out) }}\n{%- endmacro %}",
            )],
            serde_json::json!({}),
        );
        let out = render(
            &r,
            "{%- set d = {'a': 1} -%}{% do d.update({'b': 2}) %}{% set l = cols(['x', 'y']) %}\
             {{ l | join(',') }} {{ l | length }} {{ d.b }} {{ d.keys() | list }} {{ 'Y' in l }}",
        )
        .unwrap();
        assert_eq!(out.sql, "X,Y 2 2 ['a', 'b'] True");
        assert_eq!(
            mutable_literals("{%- set x = [1] -%}{% set y = z %}{% set a == [1] %}"),
            "{%- set x = __castql_mut([1]) -%}{% set y = z %}{% set a == [1] %}"
        );
    }
}
