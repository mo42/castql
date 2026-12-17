//! Project discovery and the query dependency graph.
//!
//! Layout:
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

pub use crate::graph::topo_sort;
use sqlparser::ast::{self, ObjectName, Query, SetExpr, Statement, TableFactor, TableWithJoins};
use sqlparser::parser::Parser;
use std::collections::{BTreeMap, BTreeSet, HashSet};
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
    /// The file as written, if it is a Jinja template (then `query`,
    /// `script` and `attach` come from its parse-mode rendering, and it is
    /// rendered again when compiled; see jinja.rs).
    pub template: Option<String>,
    /// The SQL the model was parsed from (rendered, for a template).
    pub sql: String,
    /// The values given to `config()`.
    pub config: serde_json::Map<String, serde_json::Value>,
    /// The fully qualified name: `[project, folders…, name]`.
    pub fqn: Vec<String>,
    /// The `source()` tables it reads, as `source.table`.
    pub sources: Vec<String>,
    /// The seeds it `ref()`s.
    pub seed_refs: BTreeSet<String>,
    /// For a data test: how its result is judged.
    pub test: Option<crate::manifest::TestInfo>,
    /// A template whose parse-mode rendering is not valid SQL (it may need
    /// the schemas of other queries): its dependencies are its `ref()`s,
    /// and it is parsed when compiled.
    pub parse_error: Option<String>,
}

/// Settings for loading a project.
#[derive(Default)]
pub struct LoadOptions {
    /// Values for `var()` (from the command line).
    pub vars: serde_json::Map<String, serde_json::Value>,
    /// The profile's target to use, instead of its default.
    pub target: Option<String>,
    /// Where profiles.yml is.
    pub profiles_dir: Option<PathBuf>,
}

pub struct Project {
    pub root: PathBuf,
    /// The project's name (its project file's `name`, else the root
    /// folder's).
    pub name: String,
    /// Whether it has a project file (dbt_project.yml).
    pub has_project_file: bool,
    pub models: BTreeMap<String, Model>,
    /// Seed name -> path relative to the project root.
    pub seeds: BTreeMap<String, PathBuf>,
    /// The tables scripts write, by key (`name_key` / `path_key`).
    pub tables: BTreeMap<String, Table>,
    /// Renders templates (see jinja.rs).
    pub renderer: crate::jinja::Renderer,
    /// The profile's target (else an in-memory DuckDB).
    pub target: crate::project_config::Target,
    /// The installed packages: their names and folders (relative to the
    /// root).
    pub packages: Vec<(String, PathBuf)>,
}

/// How a model is materialized: its `materialized` config.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Materialized {
    Table,
    /// Inlined into the models that read it; written like a table when no
    /// model reads it.
    View,
    /// Always inlined: never written.
    Ephemeral,
    /// Merged into its previous output (see driver.rs).
    Incremental,
    /// Written to a file of its own (its `location`).
    External,
    /// A snapshot: its rows' history, merged into its previous output like
    /// an incremental model (see snapshot.rs).
    Snapshot,
}

impl Materialized {
    pub fn as_str(self) -> &'static str {
        match self {
            Materialized::Table => "table",
            Materialized::View => "view",
            Materialized::Ephemeral => "ephemeral",
            Materialized::Incremental => "incremental",
            Materialized::External => "external",
            Materialized::Snapshot => "snapshot",
        }
    }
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

/// A query file (or generated test) to load.
/// The `{% snapshot name %}…{% endsnapshot %}` blocks of a file: their
/// names and bodies.
fn snapshot_blocks(src: &str) -> Result<Vec<(String, String)>, String> {
    let mut out = vec![];
    let mut rest = src;
    while let Some(start) = rest.find("{%") {
        let Some(end) = rest[start..].find("%}").map(|e| start + e) else {
            break;
        };
        let tag =
            rest[start + 2..end].trim_matches(|c: char| c == '-' || c == '+' || c.is_whitespace());
        if let Some(name) = tag.strip_prefix("snapshot ").map(str::trim) {
            let body_start = end + 2;
            let close = rest[body_start..]
                .match_indices("{%")
                .find(|(i, _)| {
                    let t = &rest[body_start + i + 2..];
                    t.trim_start_matches(['-', '+'])
                        .trim_start()
                        .starts_with("endsnapshot")
                })
                .map(|(i, _)| body_start + i)
                .ok_or_else(|| format!("snapshot `{name}` has no `{{% endsnapshot %}}`"))?;
            out.push((name.to_string(), rest[body_start..close].to_string()));
            let after = rest[close..]
                .find("%}")
                .map_or(rest.len(), |e| close + e + 2);
            rest = &rest[after..];
        } else {
            rest = &rest[end + 2..];
        }
    }
    Ok(out)
}

struct Entry {
    name: String,
    rel: PathBuf,
    src: String,
    fqn: Vec<String>,
    config: serde_json::Map<String, serde_json::Value>,
    /// For a test: its kind (`not_null`, `singular`, with its package for
    /// a package's: `my_package.not_constant`), what it is declared on, its
    /// column, its arguments.
    test: Option<(
        String,
        Option<String>,
        Option<String>,
        serde_json::Map<String, serde_json::Value>,
    )>,
    /// The project or package it belongs to.
    package: String,
}

/// The root project or an installed package.
struct Unit {
    name: String,
    /// Its folder.
    base: PathBuf,
    /// Its folder relative to the root project (empty for the root).
    dir: PathBuf,
    /// Its project file (none for castql's own layout).
    project: Option<crate::project_config::ProjectFile>,
}

fn disabled(config: &serde_json::Map<String, serde_json::Value>) -> bool {
    config.get("enabled") == Some(&serde_json::Value::Bool(false))
}

/// The fqn: the project, the folders below `base`, the name.
fn node_fqn(project: &str, path: &Path, base: &Path, name: &str) -> Vec<String> {
    let mut fqn = vec![project.to_string()];
    if let Some(parent) = path.strip_prefix(base).ok().and_then(|p| p.parent()) {
        fqn.extend(parent.iter().map(|c| c.to_string_lossy().into_owned()));
    }
    fqn.push(name.to_string());
    fqn
}

fn jinja_str(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// A YAML value as a Jinja expression. Strings that call `ref()` or
/// `source()` (`to: ref('customers')`) are expressions.
fn jinja_value(v: &serde_json::Value) -> String {
    use serde_json::Value as J;
    match v {
        J::Null => "none".into(),
        J::Bool(b) => b.to_string(),
        J::Number(n) => n.to_string(),
        J::String(s) => {
            let t = s.trim();
            if (t.starts_with("ref(") || t.starts_with("source(")) && t.ends_with(')') {
                t.to_string()
            } else {
                jinja_str(s)
            }
        }
        J::Array(a) => format!(
            "[{}]",
            a.iter().map(jinja_value).collect::<Vec<_>>().join(", ")
        ),
        J::Object(m) => format!(
            "{{{}}}",
            m.iter()
                .map(|(k, v)| format!("{}: {}", jinja_str(k), jinja_value(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// The template of a generic test: its macro called on the model (filtered
/// by `where`), wrapped for `fail_calc` and `limit`.
fn generic_test_sql(
    t: &crate::project_config::TestSpec,
    config: &serde_json::Map<String, serde_json::Value>,
) -> String {
    let model = match &t.target {
        crate::project_config::TestTarget::Model(m) => format!("ref({})", jinja_str(m)),
        crate::project_config::TestTarget::Source(s, tb) => {
            format!("source({}, {})", jinja_str(s), jinja_str(tb))
        }
    };
    let filter = config
        .get("where")
        .and_then(|w| w.as_str())
        .map_or("none".to_string(), jinja_str);
    let mut kwargs = vec![format!("model=__castql_where({model}, {filter})")];
    if let Some(c) = &t.column {
        kwargs.push(format!("column_name={}", jinja_str(c)));
    }
    for (k, v) in &t.args {
        kwargs.push(format!("{k}={}", jinja_value(v)));
    }
    // A package's test is called in its namespace: my_package.test_x(...).
    let macro_name = match t.test.split_once('.') {
        Some((pkg, name)) => format!("{pkg}.test_{name}"),
        None => format!("test_{}", t.test),
    };
    let call = format!("{{{{ {macro_name}({}) }}}}", kwargs.join(", "));
    match fail_calc(config) {
        Some(calc) => format!("select {calc} as failures from (\n{call}\n) castql_test"),
        None => match config.get("limit") {
            Some(l) if l.is_number() => {
                format!("select * from (\n{call}\n) castql_test limit {l}")
            }
            _ => call,
        },
    }
}

/// A `fail_calc` other than `count(*)`.
fn fail_calc(config: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    let calc = config.get("fail_calc")?.as_str()?.trim();
    (calc.replace(' ', "").to_lowercase() != "count(*)").then(|| calc.to_string())
}

/// How a test's result is judged, from its config.
fn test_info(
    config: &serde_json::Map<String, serde_json::Value>,
    test_name: String,
    attached: Option<String>,
    column: Option<String>,
) -> crate::manifest::TestInfo {
    let get = |k: &str, d: &str| {
        config
            .get(k)
            .and_then(|v| v.as_str())
            .unwrap_or(d)
            .to_string()
    };
    let (package, test_name) = match test_name.split_once('.') {
        Some((p, n)) => (Some(p.to_string()), n.to_string()),
        None => (None, test_name),
    };
    crate::manifest::TestInfo {
        severity: get("severity", "error").to_lowercase(),
        warn_if: get("warn_if", "!= 0"),
        error_if: get("error_if", "!= 0"),
        counted: test_name != "singular" && fail_calc(config).is_some(),
        test_name,
        package,
        attached,
        column,
        args: Default::default(),
    }
}

impl Project {
    pub fn load(root: &Path) -> Result<Project, String> {
        Project::load_with(root, LoadOptions::default())
    }

    pub fn load_with(root: &Path, opts: LoadOptions) -> Result<Project, String> {
        let root = root
            .canonicalize()
            .map_err(|e| format!("{}: {}", root.display(), e))?;
        // A project with a project file (dbt_project.yml), else castql's
        // own layout.
        let project_file = if root.join(crate::project_config::PROJECT_FILE).is_file() {
            Some(crate::project_config::ProjectFile::load(&root, &opts.vars)?)
        } else {
            None
        };
        let project_name = match &project_file {
            Some(p) => p.name.clone(),
            None => root
                .file_name()
                .map_or("castql".into(), |n| n.to_string_lossy().into_owned()),
        };
        let (target, vars) = match &project_file {
            Some(p) => (
                crate::project_config::load_target(
                    &root,
                    p,
                    opts.profiles_dir.as_deref(),
                    opts.target.as_deref(),
                    &opts.vars,
                )?,
                p.vars(&opts.vars),
            ),
            None => (
                crate::project_config::Target::default_target(),
                opts.vars.clone(),
            ),
        };
        let databases = target.databases()?;
        let profile_target = target.clone();

        // What is built: the project, then the packages installed in its
        // packages folder, each with its own paths, configs and vars.
        let mut units = vec![Unit {
            name: project_name.clone(),
            base: root.clone(),
            dir: PathBuf::new(),
            project: project_file.clone(),
        }];
        let mut package_vars = BTreeMap::new();
        if let Some(p) = &project_file {
            for pkg in p.packages(&root, &opts.vars)? {
                package_vars.insert(
                    pkg.project.name.clone(),
                    p.package_vars(&pkg.project, &opts.vars),
                );
                units.push(Unit {
                    name: pkg.project.name.clone(),
                    base: root.join(&pkg.dir),
                    dir: pkg.dir,
                    project: Some(pkg.project),
                });
            }
        }
        // A config tree of a unit (`models:`, `seeds:`, …), with the root
        // project's tree applied over a package's.
        let tree = |u: &Unit,
                    pick: fn(
            &crate::project_config::ProjectFile,
        ) -> &serde_json::Map<String, serde_json::Value>,
                    fqn: &[String]| {
            let mut config = match &u.project {
                Some(p) => crate::project_config::tree_config(pick(p), fqn),
                None => serde_json::Map::new(),
            };
            if u.base != root {
                if let Some(p) = &project_file {
                    crate::project_config::merge_config(
                        &mut config,
                        &crate::project_config::tree_config(pick(p), fqn),
                    );
                }
            }
            config
        };

        let mut seeds: BTreeMap<String, PathBuf> = BTreeMap::new();
        let mut macro_files = vec![];
        let mut props = crate::project_config::Properties::default();
        // Per unit: its properties (configs by name, snapshots, tests).
        let mut unit_props = vec![];
        for u in &units {
            let (seed_dirs, recursive, macro_dirs) = match &u.project {
                Some(p) => {
                    // Test macros are also read from tests/generic/.
                    let mut macros = p.macro_paths.clone();
                    macros.extend(p.test_paths.iter().map(|t| t.join("generic")));
                    (p.seed_paths.clone(), true, macros)
                }
                None => (
                    vec![PathBuf::from("seeds")],
                    false,
                    vec![PathBuf::from("macros"), PathBuf::from("tests/generic")],
                ),
            };
            let mut files = vec![];
            for d in &seed_dirs {
                let seeds_dir = u.base.join(d);
                if seeds_dir.is_dir() {
                    for f in crate::source::Format::ALL {
                        for ext in f.extensions() {
                            list_files(&seeds_dir, ext, recursive, &mut files)?;
                        }
                    }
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
            macro_files.extend(crate::jinja::Macros::read_dir(
                &u.base,
                &u.name,
                &macro_dirs,
                &u.dir,
            )?);
            let p = match &u.project {
                Some(proj) => {
                    let v = package_vars.get(&u.name).unwrap_or(&vars);
                    crate::project_config::load_properties(&root, &u.base, proj, &target, v)?
                }
                None => crate::project_config::Properties::default(),
            };
            for (k, s) in &p.sources {
                if let Some(other) = props.sources.get(k) {
                    return Err(format!(
                        "source `{}.{}` is declared twice: in {} and {}",
                        k.0, k.1, other.file, s.file
                    ));
                }
                props.sources.insert(k.clone(), s.clone());
            }
            unit_props.push(p);
        }
        let dispatch = project_file
            .as_ref()
            .map(|p| p.dispatch.clone())
            .unwrap_or_default();
        let macros = crate::jinja::Macros::new(&project_name, macro_files, dispatch)?;
        let renderer = crate::jinja::Renderer::new(
            macros,
            crate::jinja::Settings {
                project_name: project_name.clone(),
                vars,
                package_vars,
                target,
                sources: props.sources.clone(),
            },
        );
        // Per query: its fqn and the configs from dbt_project.yml and the
        // property files.
        #[allow(clippy::type_complexity)]
        let mut fqns: BTreeMap<
            String,
            (
                Vec<String>,
                serde_json::Map<String, serde_json::Value>,
                Option<crate::manifest::TestInfo>,
            ),
        > = BTreeMap::new();
        let mut models = BTreeMap::new();
        let mut parsed: Vec<(String, PathBuf, Parsed)> = vec![];
        // Per query: its SQL, its template, what rendering found.
        #[allow(clippy::type_complexity)]
        let mut rendered: BTreeMap<
            String,
            (
                String,
                Option<String>,
                crate::jinja::Capture,
                Option<String>,
            ),
        > = BTreeMap::new();
        // What to load: the models and snapshots, then the singular and
        // the generic tests.
        let mut entries: Vec<Entry> = vec![];
        for (u, uprops) in units.iter().zip(&unit_props) {
            // Query files, with the folder whose subfolders make up their fqn.
            let mut sql_files: Vec<(PathBuf, PathBuf)> = vec![];
            match &u.project {
                Some(p) => {
                    for d in &p.model_paths {
                        let dir = u.base.join(d);
                        if dir.is_dir() {
                            let mut files = vec![];
                            list_files(&dir, "sql", true, &mut files)?;
                            sql_files.extend(files.into_iter().map(|f| (f, dir.clone())));
                        }
                    }
                }
                None => {
                    // `queries/` (or, in older projects, `models/`), else the root.
                    let dir = ["queries", "models"]
                        .iter()
                        .map(|d| root.join(d))
                        .find(|d| d.is_dir());
                    let mut files = vec![];
                    let base = dir.clone().unwrap_or_else(|| root.clone());
                    if let Some(dir) = dir {
                        list_files(&dir, "sql", true, &mut files)?;
                    } else {
                        list_files(&root, "sql", false, &mut files)?;
                    }
                    sql_files.extend(files.into_iter().map(|f| (f, base.clone())));
                }
            }
            sql_files.sort();
            for (path, base) in sql_files {
                let name = path.file_stem().unwrap().to_string_lossy().to_string();
                let rel = path.strip_prefix(&root).unwrap_or(&path).to_path_buf();
                let fqn = node_fqn(&u.name, &path, &base, &name);
                let mut config = tree(u, |p| &p.models, &fqn);
                if let Some(c) = uprops.models.get(&name) {
                    crate::project_config::merge_config(&mut config, c);
                }
                if disabled(&config) {
                    continue;
                }
                let src = std::fs::read_to_string(&path)
                    .map_err(|e| format!("{}: {}", rel.display(), e))?;
                entries.push(Entry {
                    name,
                    rel,
                    src,
                    fqn,
                    config,
                    test: None,
                    package: u.name.clone(),
                });
            }
            // Snapshots: `{% snapshot %}` blocks in the snapshot paths, and
            // those declared with a `relation` in property files.
            let snapshot_dirs = match &u.project {
                Some(p) => p.snapshot_paths.clone(),
                None => vec![PathBuf::from("snapshots")],
            };
            let snapshot_config = |fqn: &[String], name: &str| {
                let mut config = tree(u, |p| &p.snapshots, fqn);
                if let Some(s) = uprops.snapshots.get(name) {
                    crate::project_config::merge_config(&mut config, &s.config);
                }
                config.insert("materialized".into(), "snapshot".into());
                config
            };
            for d in &snapshot_dirs {
                let dir = u.base.join(d);
                if !dir.is_dir() {
                    continue;
                }
                let mut files = vec![];
                list_files(&dir, "sql", true, &mut files)?;
                files.sort();
                for path in files {
                    let rel = path.strip_prefix(&root).unwrap_or(&path).to_path_buf();
                    let text = std::fs::read_to_string(&path)
                        .map_err(|e| format!("{}: {}", rel.display(), e))?;
                    for (name, body) in
                        snapshot_blocks(&text).map_err(|e| format!("{}: {e}", rel.display()))?
                    {
                        // [project, folders…, file, snapshot].
                        let stem = path.file_stem().unwrap().to_string_lossy().to_string();
                        let mut fqn = node_fqn(&u.name, &path, &dir, &stem);
                        fqn.push(name.clone());
                        let config = snapshot_config(&fqn, &name);
                        if disabled(&config) {
                            continue;
                        }
                        entries.push(Entry {
                            name,
                            rel: rel.clone(),
                            src: body,
                            fqn,
                            config,
                            test: None,
                            package: u.name.clone(),
                        });
                    }
                }
            }
            for (name, s) in &uprops.snapshots {
                let Some(relation) = &s.relation else {
                    continue;
                };
                let mut fqn = vec![u.name.clone()];
                fqn.extend(s.dirs.iter().cloned());
                fqn.push(name.clone());
                let config = snapshot_config(&fqn, name);
                if disabled(&config) {
                    continue;
                }
                entries.push(Entry {
                    name: name.clone(),
                    rel: PathBuf::from(&s.file).join(format!("{name}.sql")),
                    src: format!("select * from {{{{ {relation} }}}}"),
                    fqn,
                    config,
                    test: None,
                    package: u.name.clone(),
                });
            }
        }
        let model_names: BTreeSet<String> = entries.iter().map(|e| e.name.clone()).collect();
        for (u, uprops) in units.iter().zip(&unit_props) {
            // Singular tests: the .sql files of the test paths, but those in
            // `generic/`, which define generic tests (macros).
            let test_dirs = match &u.project {
                Some(p) => p.test_paths.clone(),
                None => vec![PathBuf::from("tests")],
            };
            for d in &test_dirs {
                let dir = u.base.join(d);
                if !dir.is_dir() {
                    continue;
                }
                let mut files = vec![];
                list_files(&dir, "sql", true, &mut files)?;
                files.sort();
                for path in files {
                    if path.strip_prefix(dir.join("generic")).is_ok() {
                        continue;
                    }
                    let name = path.file_stem().unwrap().to_string_lossy().to_string();
                    let rel = path.strip_prefix(&root).unwrap_or(&path).to_path_buf();
                    let fqn = node_fqn(&u.name, &path, &dir, &name);
                    let config = tree(u, |p| &p.tests, &fqn);
                    if disabled(&config) {
                        continue;
                    }
                    let src = std::fs::read_to_string(&path)
                        .map_err(|e| format!("{}: {}", rel.display(), e))?;
                    entries.push(Entry {
                        name,
                        rel,
                        src,
                        fqn,
                        config,
                        test: Some(("singular".into(), None, None, Default::default())),
                        package: u.name.clone(),
                    });
                }
            }
            // Generic tests, declared in property files.
            for t in &uprops.tests {
                let attached = match &t.target {
                    // Tests of disabled or unknown models are left out.
                    crate::project_config::TestTarget::Model(m) if !model_names.contains(m) => {
                        continue
                    }
                    crate::project_config::TestTarget::Model(m) => m.clone(),
                    crate::project_config::TestTarget::Source(s, tb) => format!("{s}.{tb}"),
                };
                let mut fqn = vec![u.name.clone()];
                fqn.extend(t.dirs.iter().cloned());
                fqn.push(t.name.clone());
                let mut config = tree(u, |p| &p.tests, &fqn);
                crate::project_config::merge_config(&mut config, &t.config);
                if disabled(&config) {
                    continue;
                }
                let (test_pkg, test_bare) = match t.test.split_once('.') {
                    Some((p, n)) => (Some(p), n),
                    None => (None, t.test.as_str()),
                };
                if !renderer.has_macro(test_pkg, &format!("test_{test_bare}")) {
                    return Err(format!(
                        "{}: test `{}` is not defined (a `{{% test {} %}}` block in the macros)",
                        t.file, t.test, t.test
                    ));
                }
                entries.push(Entry {
                    name: t.name.clone(),
                    rel: PathBuf::from(&t.file).join(format!("{}.sql", t.name)),
                    src: generic_test_sql(t, &config),
                    fqn,
                    config,
                    test: Some((
                        t.test.clone(),
                        Some(attached),
                        t.column.clone(),
                        t.args.clone(),
                    )),
                    package: u.name.clone(),
                });
            }
        }
        for e in entries {
            let Entry {
                name,
                rel,
                src,
                fqn,
                mut config,
                test,
                package,
            } = e;
            if let Some((_, other, _)) = parsed
                .iter()
                .find(|(n, _, _)| n.eq_ignore_ascii_case(&name))
            {
                return Err(format!(
                    "duplicate name `{}`: {} and {}",
                    name,
                    other.display(),
                    rel.display()
                ));
            }
            let (sql, template, capture) = if crate::jinja::is_template(&src) {
                let r = renderer
                    .render(
                        &rel.to_string_lossy(),
                        &src,
                        &name,
                        crate::jinja::Mode::Parse,
                        BTreeMap::new(),
                        &config,
                        Some(&package),
                    )
                    .map_err(|e| format!("{}: {e}", rel.display()))?;
                (r.sql, Some(src), r.capture)
            } else {
                (src, None, Default::default())
            };
            crate::project_config::merge_config(&mut config, &capture.config);
            if disabled(&config) {
                continue;
            }
            let test = test.map(|(test_name, attached, column, args)| {
                let mut info = test_info(&config, test_name, attached, column);
                info.args = args;
                info
            });
            let (mut m, parse_error) = match parse_model_attach(&sql) {
                Ok(m) => (m, None),
                Err(e) if template.is_some() => (
                    Parsed {
                        query: None,
                        script: vec![],
                        attach: vec![],
                    },
                    Some(e),
                ),
                Err(e) => return Err(format!("{}: {}", rel.display(), e)),
            };
            // The databases of the sources it reads.
            for db in &capture.databases {
                if m.attach.iter().any(|a| a.alias.eq_ignore_ascii_case(db)) {
                    continue;
                }
                let Some(a) = databases.iter().find(|a| a.alias.eq_ignore_ascii_case(db)) else {
                    return Err(format!(
                        "{}: a source is in database `{db}`, which the target does not have \
                         (attach it in profiles.yml, or give the source an external_location)",
                        rel.display()
                    ));
                };
                m.attach.push(a.clone());
            }
            fqns.insert(name.clone(), (fqn, config, test));
            rendered.insert(name.clone(), (sql, template, capture, parse_error));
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
            let (sql, template, capture, parse_error) = rendered.remove(&name).unwrap();
            let (fqn, config, test) = fqns.remove(&name).unwrap();
            let mut deps = BTreeSet::new();
            let mut seed_refs = BTreeSet::new();
            // ref() names a query or a seed (also in a comment:
            // `-- depends_on: {{ ref('x') }}`).
            for r in &capture.refs {
                if let Some((k, _)) = lookup(&names, r) {
                    deps.insert(k.clone());
                } else if let Some((k, _)) = lookup(&seeds, r) {
                    seed_refs.insert(k.clone());
                } else {
                    return Err(format!(
                        "{}: ref('{r}'): no query or seed is named `{r}`",
                        path.display()
                    ));
                }
            }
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
                    seed_refs,
                    template,
                    sql,
                    config,
                    fqn,
                    sources: capture
                        .sources
                        .iter()
                        .map(|(s, t)| format!("{s}.{t}"))
                        .collect(),
                    parse_error,
                    test,
                },
            );
        }
        Ok(Project {
            root,
            name: project_name,
            has_project_file: project_file.is_some(),
            models,
            seeds,
            tables,
            renderer,
            target: profile_target,
            packages: units.into_iter().skip(1).map(|u| (u.name, u.dir)).collect(),
        })
    }

    /// The project or installed package a file (relative to the root)
    /// belongs to, and the file relative to that package's folder.
    pub fn package_of<'a>(&'a self, path: &'a Path) -> (&'a str, &'a Path) {
        for (name, dir) in &self.packages {
            if let Ok(rest) = path.strip_prefix(dir) {
                return (name, rest);
            }
        }
        (&self.name, path)
    }

    /// How a query is materialized: its `materialized` config, by default
    /// `view` in a project with a project file and `table` otherwise.
    pub fn materialization(&self, name: &str) -> Result<Materialized, String> {
        let m = &self.models[name];
        if m.test.is_some() {
            return Ok(Materialized::Table);
        }
        let default = if self.has_project_file {
            "view"
        } else {
            "table"
        };
        let value = m.config.get("materialized");
        match value.and_then(|v| v.as_str()).unwrap_or(default) {
            "table" => Ok(Materialized::Table),
            "view" => Ok(Materialized::View),
            "ephemeral" => Ok(Materialized::Ephemeral),
            "incremental" => Ok(Materialized::Incremental),
            "external" => Ok(Materialized::External),
            "snapshot" => Ok(Materialized::Snapshot),
            other => Err(format!(
                "materialization `{other}` is not supported (table, view, ephemeral, \
                 incremental, external)"
            )),
        }
    }

    /// The DuckDB database file results are published to: the target's
    /// `path`, unless the database is in memory.
    pub fn publish_database(&self) -> Option<String> {
        let path = self.target.fields.get("path")?.as_str()?;
        (!path.is_empty() && path != ":memory:" && !path.starts_with("md:"))
            .then(|| path.to_string())
    }

    /// Whether a query is inlined into its readers rather than written:
    /// an ephemeral model, or a view that another model reads.
    pub fn is_inlined(&self, name: &str) -> bool {
        match self.materialization(name) {
            Ok(Materialized::Ephemeral) => true,
            Ok(Materialized::View) => self
                .models
                .values()
                .any(|m| m.test.is_none() && m.deps.contains(name)),
            _ => false,
        }
    }

    /// The file a query's result is written to, relative to the project
    /// root (none for an inlined query), and its format.
    pub fn output(&self, name: &str) -> Option<(String, crate::source::Format)> {
        use crate::source::Format;
        let out = crate::driver::OUT_DIR;
        if self.is_inlined(name) {
            return None;
        }
        if self.models[name].test.is_some() {
            // A test's failing rows.
            return Some((format!("{out}/tests/{name}.csv"), Format::Csv));
        }
        match self.materialization(name) {
            Ok(Materialized::External) => {
                let (path, csv) = self.external_location(name);
                Some((path, if csv { Format::Csv } else { Format::Parquet }))
            }
            // It reads its previous output.
            Ok(Materialized::Incremental | Materialized::Snapshot) => {
                Some((format!("{out}/{name}.parquet"), Format::Parquet))
            }
            _ if self.is_upstream(name) => Some((format!("{out}/{name}.parquet"), Format::Parquet)),
            _ => Some((format!("{out}/{name}.csv"), Format::Csv)),
        }
    }

    /// An external model's file: its `location`, by
    /// default `<external_root>/<name>.<format>`; and whether it is CSV.
    fn external_location(&self, name: &str) -> (String, bool) {
        let config = &self.models[name].config;
        let location = config.get("location").and_then(|v| v.as_str());
        let format = config
            .get("format")
            .and_then(|v| v.as_str())
            .map(|f| f.to_ascii_lowercase())
            .or_else(|| {
                let ext = Path::new(location?).extension()?.to_string_lossy();
                Some(ext.to_ascii_lowercase())
            })
            .unwrap_or_else(|| "parquet".into());
        let path = match location {
            Some(l) => l.to_string(),
            None => {
                let root = self
                    .target
                    .fields
                    .get("external_root")
                    .and_then(|v| v.as_str())
                    .unwrap_or(".");
                format!("{}/{name}.{format}", root.trim_end_matches('/'))
            }
        };
        let path = path.strip_prefix("./").unwrap_or(&path).to_string();
        (path, format == "csv")
    }

    /// Why a query's materialization cannot be built, if it cannot.
    pub fn materialization_error(&self, name: &str) -> Option<String> {
        let m = &self.models[name];
        let mat = match self.materialization(name) {
            Ok(x) => x,
            Err(e) => return Some(e),
        };
        let script = !m.script.is_empty();
        match mat {
            Materialized::View | Materialized::Ephemeral if script && self.is_inlined(name) => {
                Some(format!(
                    "a script cannot be materialized as `{}`",
                    mat.as_str()
                ))
            }
            Materialized::Incremental if script => {
                Some("a script cannot be materialized as `incremental`".into())
            }
            Materialized::Snapshot if script || m.query.is_none() => {
                Some("a snapshot must be a query".into())
            }
            Materialized::Snapshot => crate::snapshot::Snapshot::from_config(&m.config).err(),
            Materialized::External => {
                let fmt = m.config.get("format").and_then(|v| v.as_str());
                if let Some(f) = fmt.filter(|f| {
                    !f.eq_ignore_ascii_case("csv") && !f.eq_ignore_ascii_case("parquet")
                }) {
                    return Some(format!(
                        "external format `{f}` is not supported (csv, parquet)"
                    ));
                }
                for key in ["partition_by", "glue_register", "plugin"] {
                    if m.config.contains_key(key) {
                        return Some(format!("external models with `{key}` are not supported"));
                    }
                }
                match m.config.get("delimiter").and_then(|v| v.as_str()) {
                    Some(d) if d != "," => {
                        Some("external CSV with a delimiter other than `,` is not supported".into())
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Whether other queries read this query's output, which is then written
    /// as Parquet (fast to read back) rather than CSV.
    pub fn is_upstream(&self, name: &str) -> bool {
        self.models.values().any(|m| m.deps.contains(name))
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
