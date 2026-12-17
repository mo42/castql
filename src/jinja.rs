//! Jinja templating of query files, as in dbt (with minijinja).
//!
//! A query file is rendered twice, as dbt does:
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
//! through a global function of its name, which implements dbt's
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

/// Extracts the `{% macro %}` and `{% test %}` blocks of a macro file; dbt
/// also ignores everything else in it (`{% materialization %}` blocks are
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

/// dbt's generic tests, as dbt-core defines them.
const BUILTIN_MACROS: &str = r#"{% test not_null(model, column_name) %}
select {{ column_name }}
from {{ model }}
where {{ column_name }} is null
{% endtest %}
{% test unique(model, column_name) %}
select
    {{ column_name }} as unique_field,
    count(*) as n_records
from {{ model }}
where {{ column_name }} is not null
group by {{ column_name }}
having count(*) > 1
{% endtest %}
{% test accepted_values(model, column_name, values, quote=True) %}
with all_values as (
    select
        {{ column_name }} as value_field,
        count(*) as n_records
    from {{ model }}
    group by {{ column_name }}
)
select *
from all_values
where value_field not in (
    {% for value in values -%}
        {% if quote -%}
        '{{ value }}'
        {%- else -%}
        {{ value }}
        {%- endif -%}
        {%- if not loop.last -%},{%- endif %}
    {%- endfor %}
)
{% endtest %}
{% test relationships(model, column_name, to, field) %}
with child as (
    select {{ column_name }} as from_field
    from {{ model }}
    where {{ column_name }} is not null
),
parent as (
    select {{ field }} as to_field
    from {{ to }}
)
select
    from_field
from child
left join parent
    on child.from_field = parent.to_field
where parent.to_field is null
{% endtest %}
"#;

/// Where the lines of the prelude come from.
struct Segment {
    file: String,
    /// The block's first line in its file.
    file_line: usize,
    /// The block's first line in the prelude.
    start: usize,
}

/// The macros of a project.
#[derive(Default)]
pub struct Macros {
    prelude: String,
    /// Lines in the prelude before a template's first line.
    prelude_lines: usize,
    segments: Vec<Segment>,
    pub names: Vec<String>,
}

impl Macros {
    /// Loads the macros of the `.sql` files under `dirs` (relative to `root`).
    pub fn load(root: &Path, dirs: &[PathBuf]) -> Result<Macros, String> {
        let mut files = vec![];
        for d in dirs {
            let dir = root.join(d);
            if dir.is_dir() {
                collect_sql(&dir, &mut files)?;
            }
        }
        files.sort();
        let mut sources = vec![];
        for f in files {
            let rel = f.strip_prefix(root).unwrap_or(&f).display().to_string();
            let text = std::fs::read_to_string(&f).map_err(|e| format!("{rel}: {e}"))?;
            sources.push((rel, text));
        }
        Macros::from_sources(&sources)
    }

    /// Macros from (file name, text) pairs, after the builtin ones (which
    /// the project's macros may replace, as in dbt).
    pub fn from_sources(sources: &[(String, String)]) -> Result<Macros, String> {
        let mut m = Macros::default();
        let mut seen: BTreeMap<String, String> = BTreeMap::new();
        let mut line = 1;
        let mut files = vec![];
        let mut defined = BTreeSet::new();
        for (file, text) in sources {
            let blocks = extract_blocks(text).map_err(|e| format!("{file}: {e}"))?;
            defined.extend(blocks.iter().map(|b| b.name.clone()));
            files.push((file.clone(), blocks));
        }
        let mut builtins = extract_blocks(BUILTIN_MACROS).expect("builtin macros");
        builtins.retain(|b| !defined.contains(&b.name));
        files.insert(0, (BUILTIN_FILE.to_string(), builtins));
        for (file, blocks) in &files {
            for b in blocks {
                if let Some(other) = seen.insert(b.name.clone(), file.clone()) {
                    return Err(format!(
                        "two macros are named `{}`: in {other} and {file}",
                        b.name
                    ));
                }
                m.segments.push(Segment {
                    file: file.clone(),
                    file_line: b.line,
                    start: line,
                });
                line += b.text.matches('\n').count();
                m.prelude.push_str(&mutable_literals(&b.text));
                m.names.push(b.name.clone());
            }
        }
        // The template starts on a line of its own (shared only with the
        // end of this comment), so its line numbers are easy to map back.
        m.prelude.push_str("{#\n#}");
        m.prelude_lines = line;
        Ok(m)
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
}

/// What a renderer knows about the project.
pub struct Settings {
    pub project_name: String,
    /// Values for `var()`.
    pub vars: Map<String, Json>,
    pub target: crate::dbt::Target,
    pub sources: BTreeMap<(String, String), crate::dbt::SourceTable>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            project_name: "castql".into(),
            vars: Map::new(),
            target: crate::dbt::Target::default_target(),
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
        Relation {
            name: name.to_string(),
            sql: format!("\"{}\"", name.replace('"', "\"\"")),
            schema: "main".into(),
            database: "memory".into(),
        }
    }

    fn quoted(&self) -> String {
        self.sql.clone()
    }
}

impl fmt::Display for Relation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.sql)
    }
}

impl Object for Relation {
    fn repr(self: &Arc<Self>) -> ObjectRepr {
        ObjectRepr::Plain
    }

    fn get_value(self: &Arc<Self>, key: &Value) -> Option<Value> {
        Some(match key.as_str()? {
            "name" | "identifier" | "table" => Value::from(self.name.clone()),
            "schema" => Value::from(self.schema.clone()),
            "database" => Value::from(self.database.clone()),
            "type" => Value::from("table"),
            _ => return None,
        })
    }

    fn call_method(
        self: &Arc<Self>,
        _: &mut State<'_, '_>,
        method: &str,
        _: &[Value],
    ) -> Result<Value, Error> {
        match method {
            "render" => Ok(Value::from(self.quoted())),
            // Qualifying parts are ignored: relations are found by name.
            "include" | "quote" | "incorporate" => Ok(Value::from_object((**self).clone())),
            _ => Err(Error::from(ErrorKind::UnknownMethod)),
        }
    }

    fn render(self: &Arc<Self>, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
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
#[derive(Debug)]
struct Adapter {
    mode: Mode,
    /// Columns (name, type) of the relations the query reads.
    columns: BTreeMap<String, Vec<(String, String)>>,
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
                Ok(Value::from_iter(cols.iter().map(|(n, t)| {
                    jv(serde_json::json!({
                        "name": n,
                        "column": n,
                        "quoted": format!("\"{}\"", n.replace('"', "\"\"")),
                        "dtype": t,
                        "data_type": t,
                    }))
                })))
            }
            "quote" => {
                let (s,): (String,) = minijinja::value::from_args(args)?;
                Ok(Value::from(format!("\"{}\"", s.replace('"', "\"\""))))
            }
            _ => Err(Error::new(
                ErrorKind::UnknownMethod,
                format!("adapter.{method} is not supported"),
            )),
        }
    }
}

/// The function `mutable_literals` wraps list and dict literals in.
const MUT_FN: &str = "__castql_mut";

/// dbt templates change lists and dicts (`{% do cols.append(c) %}`), which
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
                items.push(v);
            }
            "extend" => {
                let (v,): (Value,) = minijinja::value::from_args(args)?;
                items.extend(v.try_iter()?);
            }
            "insert" => {
                let (i, v): (usize, Value) = minijinja::value::from_args(args)?;
                let i = i.min(items.len());
                items.insert(i, v);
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
            Some(slot) => slot.1 = v,
            None => items.push((k, v)),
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
                let d = d.unwrap_or(Value::from(()));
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
}

/// Calls a macro of the prelude: its return value if it called `return()`,
/// else what it rendered.
fn call_macro(state: &mut State, name: &str, args: &[Value]) -> Result<Value, Error> {
    let private = format!("{MACRO_PREFIX}{name}");
    let Some(m) = state.lookup(&private) else {
        return Err(Error::new(
            ErrorKind::UnknownFunction,
            format!("macro `{name}` is not defined here"),
        ));
    };
    RETURNS.with(|r| r.borrow_mut().push(None));
    let result = m.call(state, args);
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

/// A macro as a global: passes its arguments (keyword arguments included)
/// through unchanged.
#[derive(Debug)]
struct MacroFn(String);

impl Object for MacroFn {
    fn call(self: &Arc<Self>, state: &mut State<'_, '_>, args: &[Value]) -> Result<Value, Error> {
        call_macro(state, &self.0, args)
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
    project_name: String,
    target: crate::dbt::Target,
    sources: Arc<BTreeMap<(String, String), crate::dbt::SourceTable>>,
    run_started_at: String,
    invocation_id: String,
}

impl Renderer {
    pub fn new(macros: Macros, settings: Settings) -> Renderer {
        let Settings {
            project_name,
            vars,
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
        for name in &macros.names {
            env.add_global(name.clone(), Value::from_object(MacroFn(name.clone())));
        }
        env.add_function("tojson", |v: Value| -> Result<String, Error> {
            serde_json::to_string(&v).map_err(|e| op_error(e.to_string()))
        });
        env.add_function("fromjson", |s: String| -> Result<Value, Error> {
            let j: Json = serde_json::from_str(&s).map_err(|e| op_error(e.to_string()))?;
            Ok(jv(j))
        });
        env.add_function(MUT_FN, make_mutable);
        // A test's `where` config: the tested relation, filtered (dbt's
        // get_where_subquery).
        env.add_function(
            "__castql_where",
            |rel: Value, cond: Option<String>| -> Result<Value, Error> {
                let Some(cond) = cond else { return Ok(rel) };
                let mut r = match rel.downcast_object_ref::<Relation>() {
                    Some(r) => r.clone(),
                    None => return Err(op_error("a test's model must be a ref() or source()")),
                };
                r.sql = format!("(select * from {} where {cond}) dbt_subquery", r.sql);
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
        env.add_global("project_name", project_name.clone());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        Renderer {
            env,
            macros,
            vars,
            project_name,
            target,
            sources: Arc::new(sources),
            run_started_at: crate::manifest::utc_timestamp(now.as_secs()),
            invocation_id: format!("{:016x}{:08x}", now.as_nanos() as u64, std::process::id()),
        }
    }

    /// Whether a macro of this name exists (builtin or the project's).
    pub fn has_macro(&self, name: &str) -> bool {
        self.macros.names.iter().any(|n| n == name)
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
    ) -> Result<Rendered, String> {
        let capture = Arc::new(Mutex::new(Capture::default()));
        let used = capture.clone();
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
                Ok(Value::from_object(Relation::named(&name)))
            },
        );
        let vars = self.vars.clone();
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
        let run_query = Value::from_function(move |_: Rest<Value>| -> Result<Value, Error> {
            if execute {
                Err(op_error(
                    "run_query and statement blocks are not supported: castql renders queries when it compiles them",
                ))
            } else {
                Ok(Value::from(()))
            }
        });
        let ctx = minijinja::context! {
            ref => ref_fn,
            source => source_fn,
            config => Value::from_object(Config(capture.clone(), base_config.clone())),
            var => var_fn,
            this => Value::from_object(Relation::named(name)),
            adapter => Value::from_object(Adapter { mode, columns }),
            execute => execute,
            is_incremental => Value::from_function(move || incremental),
            run_query => run_query.clone(),
            statement => run_query,
            run_started_at => self.run_started_at.clone(),
            invocation_id => self.invocation_id.clone(),
            model => jv(serde_json::json!({
                "name": name,
                "alias": name,
                "unique_id": format!("model.{}.{name}", self.project_name),
                "resource_type": "model",
                "path": path,
                "original_file_path": path,
            })),
        };
        let full = format!("{}{}", self.macros.prelude, mutable_literals(src));
        let result = self
            .env
            .template_from_named_str(path, &full)
            .and_then(|t| t.render(ctx));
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

/// dbt's `env_var(name, default)`.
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
/// secret environment variables (dbt's `DBT_ENV_SECRET_` prefix, or a name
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
/// property files) with what dbt offers there: `env_var()`, `var()`,
/// `target` (for property files) and `doc()` (descriptions are ignored).
pub fn render_config(
    text: &str,
    vars: &Map<String, Json>,
    target: Option<&crate::dbt::Target>,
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
        let sources: Vec<(String, String)> = macros
            .iter()
            .map(|(f, t)| (f.to_string(), t.to_string()))
            .collect();
        let Json::Object(vars) = vars else { panic!() };
        let settings = Settings {
            vars,
            ..Settings::default()
        };
        Renderer::new(Macros::from_sources(&sources).unwrap(), settings)
    }

    fn render(r: &Renderer, src: &str) -> Result<Rendered, String> {
        r.render(
            "models/m.sql",
            src,
            "m",
            Mode::Compile,
            BTreeMap::new(),
            &Map::new(),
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
            .render("m.sql", src, "m", Mode::Parse, BTreeMap::new(), &Map::new())
            .unwrap();
        assert_eq!(p.sql, "SELECT False");
        let c = r
            .render("m.sql", src, "m", Mode::Compile, cols, &Map::new())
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
