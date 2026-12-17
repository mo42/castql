//! The project format: the project file, `profiles.yml`, the YAML
//! property files next to the models (sources, model configs) and the
//! config hierarchy.
//!
//! The goal is that existing DuckDB projects run unchanged. YAML files are
//! rendered with Jinja first (`env_var()`, `var()`).

use serde_json::{Map, Value as Json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const PROJECT_FILE: &str = "dbt_project.yml";

/// The project file.
#[derive(Debug, Clone)]
pub struct ProjectFile {
    pub name: String,
    pub profile: Option<String>,
    pub model_paths: Vec<PathBuf>,
    pub seed_paths: Vec<PathBuf>,
    pub macro_paths: Vec<PathBuf>,
    pub test_paths: Vec<PathBuf>,
    pub snapshot_paths: Vec<PathBuf>,
    /// `vars:`, as written (global keys and project-scoped maps).
    pub vars: Map<String, Json>,
    /// The `models:` config tree.
    pub models: Map<String, Json>,
    /// The `seeds:` config tree.
    pub seeds: Map<String, Json>,
    /// The `data_tests:` (or `tests:`) config tree.
    pub tests: Map<String, Json>,
    /// The `snapshots:` config tree.
    pub snapshots: Map<String, Json>,
    /// Where packages are installed (`packages-install-path`).
    pub packages_path: PathBuf,
    /// `dispatch:`: the packages `adapter.dispatch` searches, by namespace.
    pub dispatch: std::collections::BTreeMap<String, Vec<String>>,
}

/// An installed package.
pub struct Package {
    pub project: ProjectFile,
    /// Its folder, relative to the root project.
    pub dir: PathBuf,
}

/// The target of the profile: where the project's DuckDB database is.
#[derive(Debug, Clone)]
pub struct Target {
    pub name: String,
    pub profile_name: String,
    /// The output as written in `profiles.yml` (`type`, `path`, `schema`,
    /// `threads`, `attach`, …), with defaults filled in.
    pub fields: Map<String, Json>,
}

impl Target {
    /// The default target when a project has no profile: an in-memory
    /// DuckDB database.
    pub fn default_target() -> Target {
        Target::from_output("dev", "default", Map::new())
    }

    fn from_output(name: &str, profile: &str, mut fields: Map<String, Json>) -> Target {
        let path = fields
            .get("path")
            .and_then(|p| p.as_str())
            .map(String::from);
        let database = match path.as_deref() {
            None | Some(":memory:") | Some("") => "memory".to_string(),
            Some(p) => Path::new(p)
                .file_stem()
                .map_or("memory".to_string(), |s| s.to_string_lossy().into_owned()),
        };
        fields.entry("type").or_insert_with(|| Json::from("duckdb"));
        fields.entry("schema").or_insert_with(|| Json::from("main"));
        fields
            .entry("database")
            .or_insert_with(|| Json::from(database));
        fields.entry("threads").or_insert_with(|| Json::from(1));
        fields.insert("name".into(), Json::from(name));
        fields.insert("target_name".into(), Json::from(name));
        fields.insert("profile_name".into(), Json::from(profile));
        Target {
            name: name.to_string(),
            profile_name: profile.to_string(),
            fields,
        }
    }

    pub fn str_field(&self, k: &str) -> Option<&str> {
        self.fields.get(k).and_then(|v| v.as_str())
    }

    pub fn database(&self) -> &str {
        self.str_field("database").unwrap_or("memory")
    }

    pub fn schema(&self) -> &str {
        self.str_field("schema").unwrap_or("main")
    }

    /// The DuckDB files the target makes available, by alias: its own
    /// `path`, and its `attach:` entries.
    pub fn databases(&self) -> Result<Vec<crate::source::Attach>, String> {
        let mut out = vec![];
        if let Some(p) = self
            .str_field("path")
            .filter(|p| *p != ":memory:" && !p.is_empty())
        {
            out.push(crate::source::Attach::new(
                p,
                Some(self.database()),
                Some("duckdb"),
            )?);
        }
        for a in self
            .fields
            .get("attach")
            .and_then(|a| a.as_array())
            .into_iter()
            .flatten()
        {
            let path = a
                .get("path")
                .and_then(|p| p.as_str())
                .ok_or("profiles.yml: an `attach` entry needs a `path`")?;
            let alias = a.get("alias").and_then(|p| p.as_str());
            let ty = a.get("type").and_then(|p| p.as_str());
            out.push(crate::source::Attach::new(path, alias, ty)?);
        }
        Ok(out)
    }
}

/// A source table, from a `sources:` entry.
#[derive(Debug, Clone)]
pub struct SourceTable {
    pub source: String,
    pub name: String,
    pub identifier: String,
    pub schema: String,
    pub database: Option<String>,
    /// The source's `external_location`, formatted (`{name}`, `{identifier}`).
    pub external_location: Option<String>,
    /// The file that declares it.
    pub file: String,
    /// That file's folders below the model path (in the fqn).
    pub dirs: Vec<String>,
}

impl SourceTable {
    /// How the source appears in SQL, and the database it needs attached
    /// (by alias), if any.
    pub fn relation(&self, target: &Target) -> (String, Option<String>) {
        if let Some(loc) = &self.external_location {
            // A table function such as read_csv(...) stays as it is; a
            // path is quoted.
            return if loc.contains('(') {
                (loc.clone(), None)
            } else {
                (format!("'{}'", loc.replace('\'', "''")), None)
            };
        }
        let db = self
            .database
            .clone()
            .unwrap_or_else(|| target.database().to_string());
        let q = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
        (
            format!("{}.{}.{}", q(&db), q(&self.schema), q(&self.identifier)),
            Some(db),
        )
    }
}

/// What the YAML property files say.
#[derive(Debug, Default)]
pub struct Properties {
    /// (source name, table name) -> table.
    pub sources: BTreeMap<(String, String), SourceTable>,
    /// Model name -> its `config:` (and other settings, such as `tags`).
    pub models: BTreeMap<String, Map<String, Json>>,
    /// The generic data tests (`tests:` / `data_tests:`) declared.
    pub tests: Vec<TestSpec>,
    /// The snapshots declared in property files.
    pub snapshots: BTreeMap<String, SnapshotSpec>,
}

/// A snapshot in a property file: a snapshot with `relation`, or
/// the configs of a `{% snapshot %}` block.
#[derive(Debug, Clone, Default)]
pub struct SnapshotSpec {
    /// What it snapshots: `ref('x')` or `source('s', 't')`.
    pub relation: Option<String>,
    pub config: Map<String, Json>,
    /// The property file, relative to the root.
    pub file: String,
    /// Its folders below the snapshot (or model) path.
    pub dirs: Vec<String>,
}

/// What a generic data test tests.
#[derive(Debug, Clone, PartialEq)]
pub enum TestTarget {
    Model(String),
    Source(String, String),
}

/// A generic data test from a property file.
#[derive(Debug, Clone)]
pub struct TestSpec {
    /// The test node's name (`not_null_orders_order_id`).
    pub name: String,
    /// The test, as `{% test name %}` defines it (`not_null`), with its
    /// package for a package's test (`my_package.not_constant`).
    pub test: String,
    pub target: TestTarget,
    pub column: Option<String>,
    /// The test's arguments (not `model` and `column_name`).
    pub args: Map<String, Json>,
    pub config: Map<String, Json>,
    /// The property file.
    pub file: String,
    /// Its folders below the model path (for the fqn).
    pub dirs: Vec<String>,
}

/// Configs a test may set next to its arguments.
const TEST_CONFIGS: [&str; 14] = [
    "severity",
    "where",
    "limit",
    "warn_if",
    "error_if",
    "fail_calc",
    "store_failures",
    "store_failures_as",
    "enabled",
    "tags",
    "meta",
    "alias",
    "schema",
    "database",
];

/// Python's `str()` of a YAML value, for test names.
fn py_str(v: &Json) -> String {
    match v {
        Json::Null => "None".into(),
        Json::Bool(true) => "True".into(),
        Json::Bool(false) => "False".into(),
        Json::String(s) => s.clone(),
        Json::Number(n) => n.to_string(),
        Json::Array(a) => format!(
            "[{}]",
            a.iter()
                .map(|x| match x {
                    Json::String(s) => format!("'{s}'"),
                    other => py_str(other),
                })
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Json::Object(_) => v.to_string(),
    }
}

/// The name of a generic test: test, target and argument values.
/// (It is shortened with an md5 hash from
/// 64 characters on, but only for its file name.)
pub fn test_name(test: &str, target: &TestTarget, args: &Map<String, Json>) -> String {
    let test = test.replace('.', "_");
    let identifier = match target {
        TestTarget::Model(m) => format!("{test}_{m}"),
        TestTarget::Source(s, t) => format!("source_{test}_{s}_{t}"),
    };
    let mut flat: Vec<String> = vec![];
    let mut keys: Vec<&String> = args.keys().collect();
    keys.sort();
    for k in keys {
        if k == "model" {
            continue;
        }
        match &args[k] {
            Json::Object(m) => flat.extend(m.values().map(py_str)),
            Json::Array(a) => flat.extend(a.iter().map(py_str)),
            v => flat.push(py_str(v)),
        }
    }
    let clean: Vec<String> = flat
        .iter()
        .map(|a| {
            let mut out = String::new();
            let mut in_run = false;
            for c in a.chars() {
                if c.is_ascii_alphanumeric() || c == '_' {
                    out.push(c);
                    in_run = false;
                } else if !in_run {
                    out.push('_');
                    in_run = true;
                }
            }
            out
        })
        .collect();
    format!("{identifier}_{}", clean.join("__"))
}

/// The tests of a `tests:` (or `data_tests:`) list.
fn parse_tests(
    owner: &Json,
    target: &TestTarget,
    column: Option<&str>,
    file: &str,
    dirs: &[String],
    out: &mut Vec<TestSpec>,
) -> Result<(), String> {
    let list = owner
        .get("data_tests")
        .or(owner.get("tests"))
        .and_then(|t| t.as_array());
    for entry in list.into_iter().flatten() {
        let (test, body) = match entry {
            Json::String(s) => (s.clone(), Map::new()),
            Json::Object(m) if m.len() == 1 => {
                let (k, v) = m.iter().next().unwrap();
                (k.clone(), map(Some(v)))
            }
            Json::Object(m) if m.contains_key("test_name") => (
                m["test_name"].as_str().unwrap_or_default().to_string(),
                m.clone(),
            ),
            _ => return Err(format!("{file}: cannot read test {entry}")),
        };
        let mut args = Map::new();
        let mut config = map(body.get("config"));
        let mut custom_name = None;
        let mut column = column.map(String::from);
        if let Some(Json::Object(a)) = body.get("arguments") {
            args.extend(a.clone());
        }
        for (k, v) in &body {
            match k.as_str() {
                "config" | "arguments" | "test_name" | "description" => {}
                "name" => custom_name = v.as_str().map(String::from),
                "column_name" => column = v.as_str().map(String::from),
                k if TEST_CONFIGS.contains(&k) => {
                    config.insert(k.to_string(), v.clone());
                }
                _ => {
                    args.insert(k.clone(), v.clone());
                }
            }
        }
        let mut name_args = args.clone();
        if let Some(c) = &column {
            name_args.insert("column_name".into(), Json::from(c.clone()));
        }
        out.push(TestSpec {
            name: custom_name.unwrap_or_else(|| test_name(&test, target, &name_args)),
            // `package.test` for a package's test.
            test: test.clone(),
            target: target.clone(),
            column,
            args,
            config,
            file: file.to_string(),
            dirs: dirs.to_vec(),
        });
    }
    Ok(())
}

/// The tests of a model or source table and of its columns.
fn parse_node_tests(
    node: &Json,
    target: &TestTarget,
    file: &str,
    dirs: &[String],
    out: &mut Vec<TestSpec>,
) -> Result<(), String> {
    parse_tests(node, target, None, file, dirs, out)?;
    for c in node
        .get("columns")
        .and_then(|c| c.as_array())
        .into_iter()
        .flatten()
    {
        let Some(col) = c.get("name").and_then(|n| n.as_str()) else {
            continue;
        };
        // `quote: true` keeps the column name as written.
        let col = if c.get("quote") == Some(&Json::Bool(true)) {
            format!("\"{col}\"")
        } else {
            col.to_string()
        };
        parse_tests(c, target, Some(&col), file, dirs, out)?;
    }
    Ok(())
}

fn yaml(text: &str, file: &str) -> Result<Json, String> {
    if text.trim().is_empty() {
        return Ok(Json::Null);
    }
    serde_norway::from_str(text).map_err(|e| format!("{file}: {e}"))
}

fn str_list(v: Option<&Json>, default: &[&str]) -> Vec<PathBuf> {
    match v {
        Some(Json::Array(a)) => a
            .iter()
            .filter_map(|x| x.as_str())
            .map(PathBuf::from)
            .collect(),
        Some(Json::String(s)) => vec![PathBuf::from(s)],
        _ => default.iter().map(PathBuf::from).collect(),
    }
}

fn map(v: Option<&Json>) -> Map<String, Json> {
    match v {
        Some(Json::Object(m)) => m.clone(),
        _ => Map::new(),
    }
}

impl ProjectFile {
    pub fn load(root: &Path, cli_vars: &Map<String, Json>) -> Result<ProjectFile, String> {
        let path = root.join(PROJECT_FILE);
        let text =
            std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let text = crate::jinja::render_config(&text, cli_vars, None)
            .map_err(|e| format!("{PROJECT_FILE}: {e}"))?;
        let y = yaml(&text, PROJECT_FILE)?;
        let name = y
            .get("name")
            .and_then(|n| n.as_str())
            .ok_or(format!("{PROJECT_FILE}: `name` is missing"))?
            .to_string();
        Ok(ProjectFile {
            name,
            profile: y.get("profile").and_then(|p| p.as_str()).map(String::from),
            // Older projects call them source-paths and data-paths.
            model_paths: str_list(y.get("model-paths").or(y.get("source-paths")), &["models"]),
            seed_paths: str_list(y.get("seed-paths").or(y.get("data-paths")), &["seeds"]),
            macro_paths: str_list(y.get("macro-paths"), &["macros"]),
            test_paths: str_list(y.get("test-paths"), &["tests"]),
            snapshot_paths: str_list(y.get("snapshot-paths"), &["snapshots"]),
            vars: map(y.get("vars")),
            models: map(y.get("models")),
            seeds: map(y.get("seeds")),
            tests: map(y.get("data_tests").or(y.get("tests"))),
            snapshots: map(y.get("snapshots")),
            packages_path: y
                .get("packages-install-path")
                .and_then(|p| p.as_str())
                .map_or_else(|| PathBuf::from("dbt_packages"), PathBuf::from),
            dispatch: y
                .get("dispatch")
                .and_then(|d| d.as_array())
                .map(|entries| {
                    entries
                        .iter()
                        .filter_map(|e| {
                            let ns = e.get("macro_namespace")?.as_str()?.to_string();
                            Some((ns, str_list(e.get("search_order"), &[])))
                        })
                        .map(|(ns, order)| {
                            let order = order
                                .iter()
                                .map(|p| p.to_string_lossy().into_owned())
                                .collect();
                            (ns, order)
                        })
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    /// The installed packages. An error if packages.yml (or
    /// dependencies.yml) lists packages and none are installed.
    pub fn packages(
        &self,
        root: &Path,
        cli_vars: &Map<String, Json>,
    ) -> Result<Vec<Package>, String> {
        let dir = root.join(&self.packages_path);
        let mut out = vec![];
        if dir.is_dir() {
            let mut entries: Vec<PathBuf> = std::fs::read_dir(&dir)
                .map_err(|e| format!("{}: {e}", dir.display()))?
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.join(PROJECT_FILE).is_file())
                .collect();
            entries.sort();
            for p in entries {
                let project =
                    ProjectFile::load(&p, cli_vars).map_err(|e| format!("{}: {e}", p.display()))?;
                if project.name == self.name {
                    continue;
                }
                out.push(Package {
                    project,
                    dir: p.strip_prefix(root).unwrap_or(&p).to_path_buf(),
                });
            }
        }
        // Listed packages: `local:` ones are read where they are (unless
        // installed); the others must be installed.
        let mut remote = false;
        for f in ["packages.yml", "dependencies.yml"] {
            let Ok(text) = std::fs::read_to_string(root.join(f)) else {
                continue;
            };
            let listed = yaml(&text, f)?;
            let entries = listed.get("packages").and_then(Json::as_array);
            for entry in entries.into_iter().flatten() {
                let Some(local) = entry.get("local").and_then(Json::as_str) else {
                    remote = true;
                    continue;
                };
                let p = root.join(local);
                let project =
                    ProjectFile::load(&p, cli_vars).map_err(|e| format!("{}: {e}", p.display()))?;
                if project.name == self.name || out.iter().any(|o| o.project.name == project.name) {
                    continue;
                }
                out.push(Package {
                    project,
                    dir: PathBuf::from(local),
                });
            }
        }
        if out.is_empty() && remote {
            return Err(format!(
                "packages.yml lists packages, but none are installed in {}/: install them first",
                self.packages_path.display()
            ));
        }
        Ok(out)
    }

    /// The values of `var()` in an installed package's models: the
    /// package's own vars, then this (root) project's global vars and those
    /// it scopes to the package, then the command line's.
    pub fn package_vars(
        &self,
        package: &ProjectFile,
        cli: &Map<String, Json>,
    ) -> Map<String, Json> {
        let mut out = package.vars(&Map::new());
        let is_scope =
            |k: &String, v: &Json| v.is_object() && (k == &self.name || k == &package.name);
        for (k, v) in &self.vars {
            if !is_scope(k, v) {
                out.insert(k.clone(), v.clone());
            }
        }
        if let Some(Json::Object(scoped)) = self.vars.get(&package.name) {
            out.extend(scoped.clone());
        }
        out.extend(cli.clone());
        out
    }

    /// The values of `var()` for this project's models: global vars, then
    /// those scoped to this project, then the command line's.
    pub fn vars(&self, cli: &Map<String, Json>) -> Map<String, Json> {
        let mut out = Map::new();
        for (k, v) in &self.vars {
            if !(k == &self.name && v.is_object()) {
                out.insert(k.clone(), v.clone());
            }
        }
        if let Some(Json::Object(scoped)) = self.vars.get(&self.name) {
            out.extend(scoped.clone());
        }
        out.extend(cli.clone());
        out
    }
}

/// Finds `profiles.yml`: `--profiles-dir`, the environment variable, the
/// project root, the home directory.
fn find_profiles(root: &Path, dir: Option<&Path>) -> Option<PathBuf> {
    let candidates = [
        dir.map(PathBuf::from),
        std::env::var_os("DBT_PROFILES_DIR").map(PathBuf::from),
        Some(root.to_path_buf()),
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".dbt")),
    ];
    candidates
        .into_iter()
        .flatten()
        .map(|d| d.join("profiles.yml"))
        .find(|p| p.is_file())
}

/// The target of the project's profile (`--target`, else the profile's
/// `target:`). Without a profiles.yml defining the profile, an in-memory
/// DuckDB target named `dev`.
pub fn load_target(
    root: &Path,
    project: &ProjectFile,
    profiles_dir: Option<&Path>,
    target: Option<&str>,
    cli_vars: &Map<String, Json>,
) -> Result<Target, String> {
    let Some(profile_name) = &project.profile else {
        return Ok(Target::default_target());
    };
    let Some(path) = find_profiles(root, profiles_dir) else {
        if profiles_dir.is_some() {
            return Err(format!(
                "no profiles.yml in {}",
                profiles_dir.unwrap().display()
            ));
        }
        return Ok(Target::from_output(
            target.unwrap_or("dev"),
            profile_name,
            Map::new(),
        ));
    };
    let shown = path.display().to_string();
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{shown}: {e}"))?;
    let text =
        crate::jinja::render_config(&text, cli_vars, None).map_err(|e| format!("{shown}: {e}"))?;
    let y = yaml(&text, &shown)?;
    let Some(profile) = y.get(profile_name) else {
        return Err(format!("{shown}: profile `{profile_name}` is not defined"));
    };
    let name = target
        .map(String::from)
        .or_else(|| {
            profile
                .get("target")
                .and_then(|t| t.as_str())
                .map(String::from)
        })
        .unwrap_or_else(|| "dev".into());
    let outputs = map(profile.get("outputs"));
    let Some(Json::Object(output)) = outputs.get(&name) else {
        return Err(format!(
            "{shown}: profile `{profile_name}` has no target `{name}` (it has: {})",
            outputs.keys().cloned().collect::<Vec<_>>().join(", ")
        ));
    };
    let t = Target::from_output(&name, profile_name, output.clone());
    if let Some(ty) = t.str_field("type").filter(|t| *t != "duckdb") {
        eprintln!(
            "warning: target `{name}` has type `{ty}`; castql reads the SQL as DuckDB's dialect"
        );
    }
    Ok(t)
}

fn collect_yaml(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for e in entries {
        let p = e.map_err(|e| e.to_string())?.path();
        if p.file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with('.'))
        {
            continue;
        }
        if p.is_dir() {
            collect_yaml(&p, out)?;
        } else if p
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("yml") || e.eq_ignore_ascii_case("yaml"))
        {
            out.push(p);
        }
    }
    Ok(())
}

/// Formats `external_location` (Python `str.format` with
/// `name` and `identifier`).
fn format_location(loc: &str, name: &str, identifier: &str) -> String {
    loc.replace("{name}", name)
        .replace("{identifier}", identifier)
}

/// A setting of a source table, falling back to its source: `key` itself,
/// else in `meta:`, else in `config:` (as for
/// `external_location`).
fn setting<'a>(table: &'a Json, source: &'a Json, key: &str) -> Option<&'a str> {
    for v in [table, source] {
        for found in [
            v.get(key),
            v.get("meta").and_then(|m| m.get(key)),
            v.get("config").and_then(|m| m.get(key)),
        ] {
            if let Some(s) = found.and_then(|s| s.as_str()) {
                return Some(s);
            }
        }
    }
    None
}

/// Reads the YAML property files under the model paths.
/// The property files of a project whose folder is `base` (the root
/// project's, or an installed package's); paths in messages are relative
/// to `root`.
pub fn load_properties(
    root: &Path,
    base: &Path,
    project: &ProjectFile,
    target: &Target,
    cli_vars: &Map<String, Json>,
) -> Result<Properties, String> {
    let mut files = vec![];
    let paths: Vec<&PathBuf> = project
        .model_paths
        .iter()
        .chain(&project.snapshot_paths)
        .collect();
    for d in &paths {
        let dir = base.join(d);
        if dir.is_dir() {
            collect_yaml(&dir, &mut files)?;
        }
    }
    files.sort();
    files.dedup();
    let vars = project.vars(cli_vars);
    let mut props = Properties::default();
    for f in files {
        let rel = f.strip_prefix(root).unwrap_or(&f).display().to_string();
        let text = std::fs::read_to_string(&f).map_err(|e| format!("{rel}: {e}"))?;
        let text = crate::jinja::render_config(&text, &vars, Some(target))
            .map_err(|e| format!("{rel}: {e}"))?;
        let y = yaml(&text, &rel)?;
        // Folders below the model path, for test fqns.
        let dirs: Vec<String> = paths
            .iter()
            .find_map(|d| f.strip_prefix(base.join(d)).ok())
            .and_then(|p| p.parent())
            .map(|p| p.iter().map(|c| c.to_string_lossy().into_owned()).collect())
            .unwrap_or_default();
        for s in y
            .get("sources")
            .and_then(|s| s.as_array())
            .into_iter()
            .flatten()
        {
            let sname = s
                .get("name")
                .and_then(|n| n.as_str())
                .ok_or(format!("{rel}: a source needs a `name`"))?;
            for t in s
                .get("tables")
                .and_then(|t| t.as_array())
                .into_iter()
                .flatten()
            {
                let tname = t
                    .get("name")
                    .and_then(|n| n.as_str())
                    .ok_or(format!("{rel}: a table of source `{sname}` needs a `name`"))?;
                let identifier = t
                    .get("identifier")
                    .and_then(|n| n.as_str())
                    .unwrap_or(tname)
                    .to_string();
                let key = (sname.to_string(), tname.to_string());
                parse_node_tests(
                    t,
                    &TestTarget::Source(sname.to_string(), tname.to_string()),
                    &rel,
                    &dirs,
                    &mut props.tests,
                )?;
                if props.sources.contains_key(&key) {
                    return Err(format!("{rel}: source `{sname}.{tname}` is declared twice"));
                }
                props.sources.insert(
                    key,
                    SourceTable {
                        source: sname.to_string(),
                        name: tname.to_string(),
                        schema: t
                            .get("schema")
                            .or(s.get("schema"))
                            .and_then(|d| d.as_str())
                            .unwrap_or(sname)
                            .to_string(),
                        database: s
                            .get("database")
                            .or(t.get("database"))
                            .and_then(|d| d.as_str())
                            .map(String::from),
                        external_location: setting(t, s, "external_location")
                            .map(|l| format_location(l, tname, &identifier)),
                        identifier,
                        file: rel.clone(),
                        dirs: dirs.clone(),
                    },
                );
            }
        }
        for m in y
            .get("models")
            .and_then(|m| m.as_array())
            .into_iter()
            .flatten()
        {
            let Some(name) = m.get("name").and_then(|n| n.as_str()) else {
                return Err(format!("{rel}: a model needs a `name`"));
            };
            let mut config = map(m.get("config"));
            // Older property files set some configs directly.
            for k in ["tags", "meta", "docs"] {
                if let Some(v) = m.get(k) {
                    merge_config(&mut config, &Map::from_iter([(k.to_string(), v.clone())]));
                }
            }
            props.models.insert(name.to_string(), config);
            parse_node_tests(
                m,
                &TestTarget::Model(name.to_string()),
                &rel,
                &dirs,
                &mut props.tests,
            )?;
        }
        for s in y
            .get("snapshots")
            .and_then(|m| m.as_array())
            .into_iter()
            .flatten()
        {
            let Some(name) = s.get("name").and_then(|n| n.as_str()) else {
                return Err(format!("{rel}: a snapshot needs a `name`"));
            };
            let mut config = map(s.get("config"));
            for k in ["tags", "meta", "docs"] {
                if let Some(v) = s.get(k) {
                    merge_config(&mut config, &Map::from_iter([(k.to_string(), v.clone())]));
                }
            }
            if props.snapshots.contains_key(name) {
                return Err(format!("{rel}: snapshot `{name}` is declared twice"));
            }
            props.snapshots.insert(
                name.to_string(),
                SnapshotSpec {
                    relation: s.get("relation").and_then(|r| r.as_str()).map(String::from),
                    config,
                    file: rel.clone(),
                    dirs: dirs.clone(),
                },
            );
            parse_node_tests(
                s,
                &TestTarget::Model(name.to_string()),
                &rel,
                &dirs,
                &mut props.tests,
            )?;
        }
    }
    Ok(props)
}

/// Configs that are maps themselves (others with map values are folders).
const MAP_CONFIGS: [&str; 6] = [
    "meta",
    "docs",
    "persist_docs",
    "contract",
    "grants",
    "settings",
];

/// Merges `over` into `base`: `tags` add up, `meta` merges,
/// everything else is replaced.
pub fn merge_config(base: &mut Map<String, Json>, over: &Map<String, Json>) {
    for (k, v) in over {
        match (k.as_str(), base.get_mut(k)) {
            ("tags", Some(old)) => {
                let mut tags = tag_list(old);
                for t in tag_list(v) {
                    if !tags.contains(&t) {
                        tags.push(t);
                    }
                }
                *old = Json::from(tags);
            }
            ("meta", Some(Json::Object(old))) => {
                if let Json::Object(new) = v {
                    old.extend(new.clone());
                }
            }
            _ => {
                base.insert(k.clone(), v.clone());
            }
        }
    }
}

/// Tags, given as a string or a list.
pub fn tag_list(v: &Json) -> Vec<String> {
    match v {
        Json::String(s) => vec![s.clone()],
        Json::Array(a) => a
            .iter()
            .filter_map(|t| t.as_str().map(String::from))
            .collect(),
        _ => vec![],
    }
}

/// The configs set at one level of a `models:` tree, and its sub-trees.
fn level(tree: &Map<String, Json>) -> (Map<String, Json>, Map<String, Json>) {
    let mut config = Map::new();
    let mut children = Map::new();
    for (k, v) in tree {
        if let Some(key) = k.strip_prefix('+') {
            config.insert(key.to_string(), v.clone());
        } else if v.is_object() && !MAP_CONFIGS.contains(&k.as_str()) {
            children.insert(k.clone(), v.clone());
        } else {
            config.insert(k.clone(), v.clone());
        }
    }
    (config, children)
}

/// The config the project file gives a node with this fqn (`[project,
/// folders…, name]`): deeper levels win.
pub fn tree_config(tree: &Map<String, Json>, fqn: &[String]) -> Map<String, Json> {
    let mut out = Map::new();
    let mut node = tree.clone();
    let mut parts = fqn.iter();
    loop {
        let (config, children) = level(&node);
        merge_config(&mut out, &config);
        let Some(next) = parts.next() else { break };
        match children.get(next) {
            Some(Json::Object(child)) => node = child.clone(),
            _ => break,
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(j: Json) -> Map<String, Json> {
        match j {
            Json::Object(m) => m,
            _ => panic!(),
        }
    }

    #[test]
    fn config_hierarchy() {
        let tree = obj(serde_json::json!({
            "+materialized": "view",
            "shop": {
                "+tags": ["all"],
                "staging": {
                    "+materialized": "table",
                    "+tags": "stg",
                    "meta": {"owner": "a"},
                    "stg_orders": {"+enabled": false}
                },
                "marts": {"materialized": "table"}
            }
        }));
        let fqn = |p: &[&str]| p.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let c = tree_config(&tree, &fqn(&["shop", "staging", "stg_orders"]));
        assert_eq!(c["materialized"], "table");
        assert_eq!(c["tags"], serde_json::json!(["all", "stg"]));
        assert_eq!(c["meta"], serde_json::json!({"owner": "a"}));
        assert_eq!(c["enabled"], false);
        let c = tree_config(&tree, &fqn(&["shop", "orders"]));
        assert_eq!(c["materialized"], "view");
        let c = tree_config(&tree, &fqn(&["shop", "marts", "x"]));
        assert_eq!(c["materialized"], "table");
        let c = tree_config(&tree, &fqn(&["other", "x"]));
        assert_eq!(c["materialized"], "view");
        assert!(!c.contains_key("tags"));
    }

    #[test]
    fn generic_test_names() {
        let m = |s: &str| TestTarget::Model(s.into());
        let args = |j: Json| obj(j);
        assert_eq!(
            test_name(
                "not_null",
                &m("orders"),
                &args(serde_json::json!({"column_name": "order_id"}))
            ),
            "not_null_orders_order_id"
        );
        assert_eq!(
            test_name(
                "accepted_values",
                &m("orders"),
                &args(
                    serde_json::json!({"column_name": "status", "values": ["placed", "shipped"]})
                )
            ),
            "accepted_values_orders_status__placed__shipped"
        );
        assert_eq!(
            test_name(
                "relationships",
                &m("orders"),
                &args(
                    serde_json::json!({"column_name": "customer_id", "to": "ref('customers')", "field": "id"})
                )
            ),
            "relationships_orders_customer_id__id__ref_customers_"
        );
        assert_eq!(
            test_name(
                "unique",
                &TestTarget::Source("raw".into(), "orders".into()),
                &args(serde_json::json!({"column_name": "id"}))
            ),
            "source_unique_raw_orders_id"
        );
    }

    #[test]
    fn vars_are_scoped() {
        let p = ProjectFile {
            name: "shop".into(),
            profile: None,
            model_paths: vec![],
            seed_paths: vec![],
            macro_paths: vec![],
            test_paths: vec![],
            snapshot_paths: vec![],
            vars: obj(serde_json::json!({"a": 1, "b": 1, "shop": {"b": 2}, "other": {"c": 3}})),
            models: Map::new(),
            seeds: Map::new(),
            tests: Map::new(),
            snapshots: Map::new(),
            packages_path: PathBuf::from("dbt_packages"),
            dispatch: Default::default(),
        };
        let v = p.vars(&obj(serde_json::json!({"a": 9})));
        assert_eq!(
            Json::Object(v),
            serde_json::json!({"a": 9, "b": 2, "other": {"c": 3}})
        );
    }

    #[test]
    fn sources_render() {
        let t = Target::from_output(
            "dev",
            "p",
            obj(serde_json::json!({"type": "duckdb", "path": "data/dev.duckdb"})),
        );
        assert_eq!(t.database(), "dev");
        let mut s = SourceTable {
            source: "raw".into(),
            name: "orders".into(),
            identifier: "raw_orders".into(),
            schema: "raw".into(),
            database: None,
            external_location: None,
            file: "models/x.yml".into(),
            dirs: vec![],
        };
        assert_eq!(
            s.relation(&t),
            (
                "\"dev\".\"raw\".\"raw_orders\"".to_string(),
                Some("dev".to_string())
            )
        );
        s.external_location = Some(format_location("data/{name}.csv", "orders", "raw_orders"));
        assert_eq!(s.relation(&t), ("'data/orders.csv'".to_string(), None));
        s.external_location = Some("read_csv('x.csv')".into());
        assert_eq!(s.relation(&t).0, "read_csv('x.csv')");
    }
}
