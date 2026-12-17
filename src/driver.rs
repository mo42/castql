//! Turns queries into native binaries and executes them in dependency order.
//!
//! Artifacts live in `<root>/target/`:
//!   runtime/<key>/      the runtime header, precompiled header and object
//!                       files, built once per compiler and flags
//!   build/<query>.cpp   generated source (also the build cache key)
//!   bin/<query>         the compiled, single-purpose executable
//!   castql_manifest.json what was compiled, for the executor (see manifest.rs)
//!
//! The programs are run by the executor (exec.rs) and write
//! `target/out/<query>.csv`, or `.parquet` for queries other queries read.

use crate::compiler::{compile, Catalog};
use crate::manifest::{Column, Manifest, Node, NodeKind};
use crate::project::{Materialized, Model, Project};
use crate::types::Schema;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

pub const OUT_DIR: &str = "target/out";

pub struct Options {
    pub cxx: String,
    pub native: bool,
    pub static_link: bool,
    pub jobs: usize,
}

impl Options {
    /// Flags for compiling (also the runtime library and precompiled header).
    pub fn compile_flags(&self) -> Vec<String> {
        let mut f: Vec<String> = [
            "-std=c++20",
            "-O2",
            "-DNDEBUG",
            "-fno-exceptions",
            "-fno-rtti",
            "-fno-asynchronous-unwind-tables",
            "-ffunction-sections",
            "-fdata-sections",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        if self.native {
            f.push("-march=native".into());
        }
        f
    }

    /// Link flags; static linking is added by the runtime's probe (see
    /// `link_mode`).
    pub fn link_flags(&self) -> Vec<String> {
        vec!["-Wl,--gc-sections".to_string(), "-s".to_string()]
    }

    /// Libraries, after the objects: compression libraries are loaded with
    /// dlopen when a Parquet file needs them.
    pub fn link_libs(&self) -> Vec<String> {
        if cfg!(target_os = "linux") {
            vec!["-ldl".into()]
        } else {
            vec![]
        }
    }
}

pub const RUNTIME_HPP: &str = include_str!("../runtime/castql_runtime.hpp");
pub const RUNTIME_CPP: &str = include_str!("../runtime/castql_runtime.cpp");
pub const RUNTIME_IO_CPP: &str = include_str!("../runtime/castql_io.cpp");

/// The runtime, built once per compiler and flags in
/// `target/runtime/<key>/`: the header, a precompiled header and the object
/// files of `castql_runtime.cpp` and `castql_io.cpp`, which every query links.
pub struct Runtime {
    pub key: String,
    dir: PathBuf,
    objs: Vec<PathBuf>,
    /// How binaries are linked: `-static`, or as much of it as works here.
    link_args: Vec<String>,
    /// Compiler arguments that use the precompiled header, if it built.
    pch_args: Vec<String>,
}

fn run_cxx(cxx: &str, args: &[String], dir: &Path) -> Result<(), String> {
    let out = Command::new(cxx)
        .args(args)
        .current_dir(dir)
        .output()
        .map_err(|e| format!("cannot run C++ compiler `{cxx}`: {e} (set CXX or --cxx)"))?;
    if out.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr);
        Err(stderr.lines().take(30).collect::<Vec<_>>().join("\n"))
    }
}

fn prepare_runtime(project: &Project, opts: &Options) -> Result<Runtime, String> {
    use std::hash::{Hash, Hasher};
    let version = Command::new(&opts.cxx)
        .arg("--version")
        .output()
        .map_err(|e| {
            format!(
                "cannot run C++ compiler `{}`: {e} (set CXX or --cxx)",
                opts.cxx
            )
        })?;
    let version = String::from_utf8_lossy(&version.stdout).to_string();
    let clang = version.contains("clang");
    let flags = opts.compile_flags();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (
        RUNTIME_HPP,
        RUNTIME_CPP,
        RUNTIME_IO_CPP,
        &opts.cxx,
        &version,
        &flags,
    )
        .hash(&mut h);
    let key = format!("{:016x}", h.finish());
    let base = target_dir(project, "runtime");
    let dir = base.join(&key);
    let io = |p: &Path, e: std::io::Error| format!("{}: {e}", p.display());
    let pch = dir.join(if clang {
        "castql_runtime.hpp.pch"
    } else {
        "castql_runtime.hpp.gch"
    });
    let failed = dir.join("pch.failed");
    let obj = dir.join("castql_runtime.o");
    let io_obj = dir.join("castql_io.o");
    // Every file is written under a temporary name and renamed into place,
    // so concurrent castql processes never see a partial file (their results
    // are identical).
    let tmp_name = |f: &str| format!(".{f}.{}.tmp", std::process::id());
    let publish = |f: &str, text: &str| -> Result<(), String> {
        let t = dir.join(tmp_name(f));
        std::fs::write(&t, text).map_err(|e| io(&t, e))?;
        std::fs::rename(&t, dir.join(f)).map_err(|e| io(&dir.join(f), e))
    };
    let build = |src: &str, out: &Path, extra: &[&str]| -> Result<(), String> {
        let t = tmp_name(&out.file_name().unwrap().to_string_lossy());
        let mut args = flags.clone();
        args.extend(extra.iter().map(|s| s.to_string()));
        args.extend([src, "-o", &t].map(String::from));
        let r = run_cxx(&opts.cxx, &args, &dir);
        match &r {
            Ok(()) => std::fs::rename(dir.join(&t), out).map_err(|e| io(out, e))?,
            Err(_) => {
                let _ = std::fs::remove_file(dir.join(&t));
            }
        }
        r
    };
    let need_obj = !obj.is_file() || !io_obj.is_file();
    let need_pch = !pch.is_file() && !failed.is_file();
    if need_obj || need_pch {
        std::fs::create_dir_all(&dir).map_err(|e| io(&dir, e))?;
        if need_obj {
            // Runtimes built for other compilers, flags or castql versions.
            for e in std::fs::read_dir(&base).into_iter().flatten().flatten() {
                if e.file_name().to_string_lossy() != key.as_str() {
                    let _ = std::fs::remove_dir_all(e.path());
                }
            }
        }
        publish("castql_runtime.hpp", RUNTIME_HPP)?;
        publish("castql_runtime.cpp", RUNTIME_CPP)?;
        publish("castql_io.cpp", RUNTIME_IO_CPP)?;
        // The object files and the precompiled header are built in parallel.
        // The header is built in place (clang records its path) and is
        // optional: without it, queries just parse the header.
        let (r_obj, r_io, r_pch) = std::thread::scope(|sc| {
            let h = sc.spawn(|| {
                need_pch.then(|| build("castql_runtime.hpp", &pch, &["-x", "c++-header"]))
            });
            let io = sc.spawn(|| need_obj.then(|| build("castql_io.cpp", &io_obj, &["-c"])));
            let o = need_obj.then(|| build("castql_runtime.cpp", &obj, &["-c"]));
            (o, io.join().unwrap(), h.join().unwrap())
        });
        for r in [r_obj, r_io] {
            if let Some(Err(e)) = r {
                return Err(format!("building the castql runtime failed:\n{e}"));
            }
        }
        if let Some(Err(_)) = r_pch {
            let _ = std::fs::write(&failed, "");
        }
    }
    let pch_args = if !pch.is_file() {
        vec![]
    } else if clang {
        vec!["-include-pch".into(), pch.display().to_string()]
    } else {
        vec!["-Winvalid-pch".into()] // gcc finds castql_runtime.hpp.gch itself
    };
    let link_args = if opts.static_link {
        link_mode(&dir, opts, &flags)?
    } else {
        vec![]
    };
    Ok(Runtime {
        key,
        dir,
        objs: vec![obj, io_obj],
        link_args,
        pch_args,
    })
}

/// Static linking: binaries are run over and over, and a static binary
/// starts about 1 ms faster (no libstdc++ to load and relocate). Full
/// `-static` needs the static C and C++ libraries; without them, libstdc++
/// and libgcc alone are linked statically if possible. (musl is not
/// considered: its allocator is ~5x slower than glibc's.) Probed once and
/// remembered in `link.txt`, together with where the compiler finds the
/// static libraries, so that installing them later triggers a new probe.
fn link_mode(dir: &Path, opts: &Options, flags: &[String]) -> Result<Vec<String>, String> {
    let saved = dir.join("link.txt");
    let libs: Vec<String> = ["libc.a", "libstdc++.a"]
        .iter()
        .map(|l| {
            Command::new(&opts.cxx)
                .arg(format!("-print-file-name={l}"))
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default()
        })
        .collect();
    let stamp = format!("# {}", libs.join(" "));
    if let Ok(t) = std::fs::read_to_string(&saved) {
        let mut lines = t.lines();
        if lines.next() == Some(stamp.as_str()) {
            return Ok(lines
                .next()
                .unwrap_or("")
                .split_whitespace()
                .map(String::from)
                .collect());
        }
    }
    let src = dir.join(format!(".probe.{}.cpp", std::process::id()));
    let bin = dir.join(format!(".probe.{}", std::process::id()));
    std::fs::write(
        &src,
        "#include <string>\n#include <dlfcn.h>\n\
         int main(int c, char** v) { std::string s(v[0]); return dlopen(nullptr, RTLD_NOW) == nullptr && s.empty(); }\n",
    )
    .map_err(|e| format!("{}: {e}", src.display()))?;
    let candidates: [&[&str]; 2] = [&["-static"], &["-static-libstdc++", "-static-libgcc"]];
    let mut chosen: Vec<String> = vec![];
    for c in candidates {
        let mut args = flags.to_vec();
        args.extend(c.iter().map(|s| s.to_string()));
        args.extend([
            "-o".into(),
            bin.display().to_string(),
            src.display().to_string(),
        ]);
        args.extend(opts.link_libs());
        if run_cxx(&opts.cxx, &args, dir).is_ok() {
            chosen = c.iter().map(|s| s.to_string()).collect();
            break;
        }
    }
    let _ = std::fs::remove_file(&src);
    let _ = std::fs::remove_file(&bin);
    match chosen.first().map(String::as_str) {
        Some("-static") => {}
        Some(_) => eprintln!(
            "note: linking libstdc++ statically, the C library dynamically \
             (install the static C library, e.g. glibc-static, for fully static binaries)"
        ),
        None => eprintln!(
            "note: linking dynamically: no static C/C++ libraries found \
             (install e.g. glibc-static and libstdc++-static, or pass --dynamic)"
        ),
    }
    let t = dir.join(format!(".link.{}.tmp", std::process::id()));
    if std::fs::write(&t, format!("{stamp}\n{}\n", chosen.join(" "))).is_ok() {
        let _ = std::fs::rename(&t, &saved);
    }
    Ok(chosen)
}

pub struct Generated {
    pub name: String,
    /// The SQL compiled (rendered, for a template).
    pub sql: String,
    /// Whether it has a result (a script need not).
    pub has_query: bool,
    pub cpp: String,
    pub schema: Schema,
    pub plan: String,
    /// Inlined into its readers: no program of its own (`cpp` is empty).
    pub inlined: bool,
    /// The incremental program of this model (see `incremental_sql`).
    pub incremental_of: Option<String>,
    /// Its template ran queries when compiled: it is compiled again when it
    /// runs, after what it reads.
    pub queried: bool,
}

/// The program that publishes results to a DuckDB database (see
/// exec.rs): it runs the SQL on its standard input on the database file
/// named by its argument, after dropping the objects that leading
/// `#drop\t<schema>\t<name>` lines name.
pub const PUBLISH_BIN: &str = "__castql_publish";
const PUBLISH_CPP: &str =
    "#include \"castql_runtime.hpp\"\n#include <iostream>\n#include <iterator>\n\
int main(int argc, char** argv) {\n\
  castql::set_args(argc, argv);\n\
  if (argc != 2) {\n\
    std::fprintf(stderr, \"usage: %s DATABASE < SQL\\n\", argv[0]);\n\
    return 2;\n\
  }\n\
  std::vector<std::pair<std::string, std::string>> drops;\n\
  std::string line, sql;\n\
  while (std::getline(std::cin, line)) {\n\
    if (sql.empty() && line.rfind(\"#drop\\t\", 0) == 0) {\n\
      size_t t = line.find('\\t', 6);\n\
      drops.emplace_back(line.substr(6, t - 6), line.substr(t + 1));\n\
    } else {\n\
      sql += line + '\\n';\n\
    }\n\
  }\n\
  castql::duckdb_execute(argv[1], drops, sql);\n\
  return 0;\n\
}\n";

/// A message with the values of secret environment variables hidden.
pub fn scrub_secrets(text: &str) -> String {
    crate::jinja::scrub_secrets(text)
}

/// The name an incremental model's second program is built under.
pub fn incremental_bin(name: &str) -> String {
    format!("{name}.incremental")
}

/// Why a query could not be built or run.
#[derive(Clone)]
pub enum Failure {
    Error(String),
    /// An upstream query failed.
    Skipped(String),
    /// Compiled when it runs: its template queries what is not built yet
    /// (or is downstream of such a query).
    Deferred(String),
}

impl Failure {
    /// Whether it stops the compilation from succeeding (a deferred query
    /// is compiled later, by `castql`).
    pub fn is_error(&self) -> bool {
        !matches!(self, Failure::Deferred(_))
    }
}

/// What a query that `deps` reads failing (or being deferred) makes of it.
fn upstream_failure(
    failures: &Failures,
    deps: &std::collections::BTreeSet<String>,
) -> Option<Failure> {
    let d = deps.iter().find(|d| failures.contains_key(*d))?;
    Some(match &failures[d] {
        Failure::Deferred(_) => {
            Failure::Deferred(format!("it reads `{d}`, which is compiled when it runs"))
        }
        _ => Failure::Skipped(d.clone()),
    })
}

/// Dependencies are what parsing found: a ref only reached when
/// executing is an error.
fn undeclared_refs(project: &Project, model: &Model, refs: &[String]) -> Result<(), String> {
    for x in refs {
        if let Some((k, _)) = crate::project::lookup(&project.models, x) {
            if !model.deps.contains(k) {
                return Err(format!(
                    "ref('{x}') is only reached when executing: declare it with \
                     `-- depends_on: {{{{ ref('{x}') }}}}`"
                ));
            }
        }
    }
    Ok(())
}

/// Runs the queries templates run when compiled (`run_query`,
/// `statement`): in an in-memory DuckDB database where the target's
/// databases are attached, and seeds and the outputs queries have written
/// so far are views named after them.
///
/// Views and ephemeral models (inlined: they have no output) are added as
/// views of their compiled SQL through the returned list, as they compile.
pub fn query_runner(project: &Project) -> (crate::jinja::QueryRunner, Arc<Mutex<Vec<String>>>) {
    let root = project.root.clone();
    let mut setup = vec![format!(
        "SET file_search_path = {}",
        sql_lit(&root.to_string_lossy())
    )];
    if let Ok(dbs) = project.target.databases() {
        for a in dbs
            .iter()
            .filter(|a| a.kind == crate::source::AttachKind::Duckdb)
        {
            if root.join(&a.target).is_file() {
                setup.push(format!(
                    "ATTACH {} AS {} (READ_ONLY)",
                    sql_lit(&root.join(&a.target).to_string_lossy()),
                    crate::duckdb::quote_ident(&a.alias)
                ));
            }
        }
    }
    for (name, path) in &project.seeds {
        setup.push(format!(
            "CREATE VIEW {} AS SELECT * FROM read_csv({}, header = true)",
            crate::duckdb::quote_ident(name),
            sql_lit(&root.join(path).to_string_lossy())
        ));
    }
    for name in project.models.keys() {
        let Some((out, format)) = project.output(name) else {
            continue;
        };
        let file = root.join(&out);
        if !file.is_file() || project.models[name].test.is_some() {
            continue;
        }
        let read = if format == crate::source::Format::Parquet {
            "read_parquet"
        } else {
            "read_csv"
        };
        setup.push(format!(
            "CREATE VIEW {} AS SELECT * FROM {read}({})",
            crate::duckdb::quote_ident(name),
            sql_lit(&file.to_string_lossy())
        ));
    }
    let session: Mutex<Option<crate::duckdb::Session>> = Mutex::new(None);
    let views: Arc<Mutex<Vec<String>>> = Arc::default();
    let pending = views.clone();
    let runner = Arc::new(move |sql: &str| {
        let mut s = session.lock().unwrap();
        if s.is_none() {
            let new = crate::duckdb::Session::memory()?;
            for stmt in &setup {
                // A file that cannot be read is a relation that does not
                // exist (yet).
                let _ = new.execute(stmt);
            }
            *s = Some(new);
        }
        let s = s.as_ref().unwrap();
        for v in pending.lock().unwrap().drain(..) {
            let _ = s.execute(&v);
        }
        s.table(sql)
    });
    (runner, views)
}

fn sql_lit(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

pub type Failures = BTreeMap<String, Failure>;

/// Generates C++ for the given queries (which must be in dependency order).
/// Upstream queries outside `order` are code-generated too, since their output
/// schemas are needed. A query that fails to compile doesn't stop the others;
/// only its downstream queries are skipped.
pub fn generate(project: &Project, order: &[String]) -> Result<(Vec<Generated>, Failures), String> {
    let full = project.execution_order(order)?;
    let mut schemas: BTreeMap<String, Schema> = BTreeMap::new();
    // Tables written by the scripts compiled so far.
    let mut tables: BTreeMap<String, crate::binder::TableInfo> = BTreeMap::new();
    let mut out = vec![];
    let mut failures = Failures::new();
    // Views and ephemeral models, bound in their readers; and the databases
    // each query attaches, with those of the inlined queries it reads.
    let mut inline: BTreeMap<String, Box<sqlparser::ast::Query>> = BTreeMap::new();
    let mut attaches: BTreeMap<String, Vec<crate::source::Attach>> = BTreeMap::new();
    // Outputs not at `OUT_DIR/<name>.parquet`.
    let mut model_files: BTreeMap<String, (String, crate::source::Format)> = BTreeMap::new();
    // The queries whose templates ran queries.
    let mut queried = std::collections::BTreeSet::new();
    let (runner, inlined_views) = query_runner(project);
    project.renderer.set_runner(runner);
    for name in &full {
        let model = &project.models[name];
        if let Some(f) = upstream_failure(&failures, &model.deps) {
            failures.insert(name.clone(), f);
            continue;
        }
        if let Some(e) = project.materialization_error(name) {
            failures.insert(
                name.clone(),
                Failure::Error(format!("{}: {e}", model.path.display())),
            );
            continue;
        }
        let mode = crate::jinja::Mode::Compile;
        // (Cleared first: a model without a template renders nothing.)
        crate::jinja::take_render_effects();
        let rendered = render(project, name, model, &schemas, mode);
        let (missing, refs) = crate::jinja::take_render_effects();
        if let Err(e) = undeclared_refs(project, model, &refs) {
            failures.insert(
                name.clone(),
                Failure::Error(format!("{}: {e}", model.path.display())),
            );
            continue;
        }
        // A query on what is not built yet: compiled when it runs.
        if let Some(what) = missing {
            failures.insert(
                name.clone(),
                Failure::Deferred(format!("{}: it queries {what}", model.path.display())),
            );
            continue;
        }
        let rerendered = match rendered {
            Ok((m, q)) => {
                if q {
                    queried.insert(name.clone());
                }
                m
            }
            Err(e) => {
                failures.insert(
                    name.clone(),
                    Failure::Error(format!("{}: {e}", model.path.display())),
                );
                continue;
            }
        };
        let model = rerendered.as_ref().unwrap_or(model);
        // A snapshot's first run: its query's rows with the snapshot's
        // columns.
        let wrapped;
        let model = if project.materialization(name) == Ok(Materialized::Snapshot) {
            let snap = crate::snapshot::Snapshot::from_config(&model.config);
            match snap.and_then(|s| with_sql(model, s.first_sql(&model.sql))) {
                Ok(m) => {
                    wrapped = m;
                    &wrapped
                }
                Err(e) => {
                    failures.insert(
                        name.clone(),
                        Failure::Error(format!("{}: {e}", model.path.display())),
                    );
                    continue;
                }
            }
        } else {
            model
        };
        let mut attach = model.attach.clone();
        for d in model.deps.iter().filter(|d| inline.contains_key(*d)) {
            for a in &attaches[d] {
                if !attach
                    .iter()
                    .any(|b| b.alias.eq_ignore_ascii_case(&a.alias))
                {
                    attach.push(a.clone());
                }
            }
        }
        let cat = Catalog {
            root: &project.root,
            models: &schemas,
            seeds: &project.seeds,
            out_dir: OUT_DIR,
            model_files: &model_files,
            inline: &inline,
            attach: &attach,
            tables: &tables,
        };
        let result = compile(name, model, &cat);
        let compiled = match result {
            Ok(c) => c,
            Err(e) => {
                failures.insert(
                    name.clone(),
                    Failure::Error(format!("{}: {e}", model.path.display())),
                );
                continue;
            }
        };
        if model.query.is_some() {
            schemas.insert(name.clone(), compiled.schema.clone());
        }
        tables.extend(compiled.tables);
        let inlined = project.is_inlined(name);
        if inlined {
            inlined_views.lock().unwrap().push(format!(
                "CREATE OR REPLACE VIEW {} AS {}",
                crate::duckdb::quote_ident(name),
                model.sql
            ));
            inline.insert(name.clone(), model.query.clone().unwrap());
        } else if let Some((path, format)) = project.output(name) {
            if path != format!("{OUT_DIR}/{name}.parquet") {
                model_files.insert(name.clone(), (path, format));
            }
        }
        // An incremental model's second program: the rows the model selects
        // when `is_incremental()`, merged into its previous output.
        let incremental = if matches!(
            project.materialization(name),
            Ok(Materialized::Incremental | Materialized::Snapshot)
        ) {
            let cat = Catalog {
                root: &project.root,
                models: &schemas,
                seeds: &project.seeds,
                out_dir: OUT_DIR,
                model_files: &model_files,
                inline: &inline,
                attach: &attach,
                tables: &tables,
            };
            match incremental_program(project, name, &project.models[name], &schemas, &cat) {
                Ok(g) => Some(g),
                Err(e) => {
                    failures.insert(
                        name.clone(),
                        Failure::Error(format!("{} (incremental run): {e}", model.path.display())),
                    );
                    continue;
                }
            }
        } else {
            None
        };
        attaches.insert(name.clone(), attach);
        if order.contains(name) {
            out.push(Generated {
                name: name.clone(),
                sql: model.sql.clone(),
                has_query: model.query.is_some(),
                cpp: if inlined { String::new() } else { compiled.cpp },
                schema: compiled.schema,
                plan: compiled.plan,
                inlined,
                incremental_of: None,
                queried: queried.contains(name),
            });
            out.extend(incremental);
        }
    }
    Ok((out, failures))
}

/// The model with other SQL (a snapshot's, around its query).
fn with_sql(model: &Model, sql: String) -> Result<Model, String> {
    let parsed = crate::project::parse_model_attach(&sql).map_err(|e| format!("{e}\n{sql}"))?;
    let mut attach = parsed.attach;
    for a in &model.attach {
        if !attach
            .iter()
            .any(|b| b.alias.eq_ignore_ascii_case(&a.alias))
        {
            attach.push(a.clone());
        }
    }
    Ok(Model {
        path: model.path.clone(),
        query: parsed.query,
        script: parsed.script,
        attach,
        deps: model.deps.clone(),
        template: model.template.clone(),
        sql,
        config: model.config.clone(),
        fqn: model.fqn.clone(),
        sources: model.sources.clone(),
        seed_refs: model.seed_refs.clone(),
        test: None,
        parse_error: None,
    })
}

/// The program of an incremental model's runs on top of its previous
/// output (`{{ this }}`).
fn incremental_program(
    project: &Project,
    name: &str,
    model: &Model,
    schemas: &BTreeMap<String, Schema>,
    cat: &Catalog,
) -> Result<Generated, String> {
    let snapshot = project.materialization(name) == Ok(Materialized::Snapshot);
    // A snapshot's query is the same on every run.
    let mode = if snapshot {
        crate::jinja::Mode::Compile
    } else {
        crate::jinja::Mode::Incremental
    };
    let (rendered, _) = render(project, name, model, schemas, mode)?;
    let new = rendered.as_ref().unwrap_or(model);
    let sql = if snapshot {
        let target: Vec<(String, String)> = (schemas[name].cols.iter())
            .map(|c| (c.name.clone(), c.ty.base.sql_name()))
            .collect();
        crate::snapshot::Snapshot::from_config(&model.config)?.merge_sql(
            &crate::duckdb::quote_ident(name),
            &new.sql,
            &target,
        )
    } else {
        let cols: Vec<String> = schemas[name].cols.iter().map(|c| c.name.clone()).collect();
        incremental_sql(name, &new.sql, &cols, &model.config)?
    };
    let mut parsed = crate::project::parse_model_attach(&sql).map_err(|e| format!("{e}\n{sql}"))?;
    for a in &cat.attach.to_vec() {
        if !parsed
            .attach
            .iter()
            .any(|b| b.alias.eq_ignore_ascii_case(&a.alias))
        {
            parsed.attach.push(a.clone());
        }
    }
    let attach = parsed.attach.clone();
    let cat = Catalog {
        attach: &attach,
        ..*cat
    };
    let m = Model {
        path: model.path.clone(),
        query: parsed.query,
        script: parsed.script,
        attach: parsed.attach,
        deps: model.deps.clone(),
        template: None,
        sql: sql.clone(),
        config: model.config.clone(),
        fqn: model.fqn.clone(),
        sources: model.sources.clone(),
        seed_refs: model.seed_refs.clone(),
        test: None,
        parse_error: None,
    };
    let bin = incremental_bin(name);
    let compiled = compile(&bin, &m, &cat)?;
    let want: Vec<_> = schemas[name].cols.iter().map(|c| (&c.name, c.ty)).collect();
    let got: Vec<_> = compiled
        .schema
        .cols
        .iter()
        .map(|c| (&c.name, c.ty))
        .collect();
    if want != got {
        return Err(format!(
            "its incremental run selects other columns or types than its full run ({}; {})",
            describe_cols(&want),
            describe_cols(&got)
        ));
    }
    Ok(Generated {
        name: bin,
        sql,
        has_query: true,
        cpp: compiled.cpp,
        schema: compiled.schema,
        plan: compiled.plan,
        inlined: false,
        incremental_of: Some(name.to_string()),
        queried: false,
    })
}

fn describe_cols(cols: &[(&String, crate::types::Ty)]) -> String {
    let parts: Vec<String> = cols
        .iter()
        .map(|(n, t)| format!("{n} {}", t.sql_name()))
        .collect();
    parts.join(", ")
}

/// The SQL of an incremental run: the
/// previous output (`"<name>"`), less the rows the new ones replace, then
/// the new rows (`new`, the model rendered with `is_incremental()`).
fn incremental_sql(
    name: &str,
    new: &str,
    cols: &[String],
    config: &serde_json::Map<String, serde_json::Value>,
) -> Result<String, String> {
    use serde_json::Value;
    let q = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    let strategy = config
        .get("incremental_strategy")
        .and_then(|v| v.as_str())
        .unwrap_or("delete+insert");
    let keys: Vec<String> = match config.get("unique_key") {
        None | Some(Value::Null) => vec![],
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| {
                v.as_str()
                    .map(String::from)
                    .ok_or("unique_key must be a column or a list")
            })
            .collect::<Result<_, _>>()?,
        Some(_) => return Err("unique_key must be a column or a list of columns".into()),
    };
    let predicates: Vec<String> = match config.get("incremental_predicates") {
        None | Some(Value::Null) => vec![],
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect(),
        Some(_) => return Err("incremental_predicates must be a list of conditions".into()),
    };
    match strategy {
        "append" | "delete+insert" => {}
        "merge" => {
            for k in [
                "merge_update_columns",
                "merge_exclude_columns",
                "merge_clauses",
            ] {
                if config.contains_key(k) {
                    return Err(format!("the merge strategy with `{k}` is not supported"));
                }
            }
            if keys.is_empty() {
                return Err("the merge strategy needs a unique_key".into());
            }
        }
        other => {
            return Err(format!(
                "incremental strategy `{other}` is not supported (append, delete+insert, merge)"
            ))
        }
    }
    let list = cols.iter().map(|c| q(c)).collect::<Vec<_>>().join(", ");
    let new = new.trim_end().trim_end_matches(';');
    let this = q(name);
    let mut sql = format!(
        "WITH \"__castql_new\" AS (\n{new}\n)\nSELECT {list} FROM {this} AS DBT_INCREMENTAL_TARGET"
    );
    if strategy != "append" && !keys.is_empty() {
        let matched = if let [k] = keys.as_slice() {
            format!("({k}) IN (SELECT ({k}) FROM \"__castql_new\")")
        } else {
            let on: Vec<String> = keys
                .iter()
                .map(|k| format!("DBT_INTERNAL_SOURCE.{k} = DBT_INCREMENTAL_TARGET.{k}"))
                .collect();
            format!(
                "EXISTS (SELECT 1 FROM \"__castql_new\" AS DBT_INTERNAL_SOURCE WHERE {})",
                on.join(" AND ")
            )
        };
        let mut cond = vec![matched];
        cond.extend(predicates.iter().map(|p| format!("({p})")));
        sql += &format!("\nWHERE NOT coalesce({}, false)", cond.join(" AND "));
    }
    sql += &format!("\nUNION ALL\nSELECT {list} FROM \"__castql_new\"\n");
    Ok(sql)
}

/// Renders a template query in compile mode, with the schemas of the
/// queries it reads. Returns the query parsed again, unless its SQL is the
/// same as when the project loaded.
fn render(
    project: &Project,
    name: &str,
    model: &Model,
    schemas: &BTreeMap<String, Schema>,
    mode: crate::jinja::Mode,
) -> Result<(Option<Model>, bool), String> {
    let Some(template) = &model.template else {
        return Ok((None, false));
    };
    let columns = model
        .deps
        .iter()
        .filter_map(|d| {
            let s = schemas.get(d)?;
            let cols = s
                .cols
                .iter()
                .map(|c| (c.name.clone(), c.ty.base.sql_name()))
                .collect();
            Some((d.clone(), cols))
        })
        .collect();
    let r = project.renderer.render(
        &model.path.to_string_lossy(),
        template,
        name,
        mode,
        columns,
        &model.config,
        Some(project.package_of(&model.path).0),
    )?;
    undeclared_refs(project, model, &r.capture.refs)?;
    let queried = r.capture.queried;
    if r.sql == model.sql && model.parse_error.is_none() {
        return Ok((None, queried));
    }
    let mut p = crate::project::parse_model_attach(&r.sql)?;
    // The databases of its sources, attached when the project loaded.
    for a in &model.attach {
        if !p
            .attach
            .iter()
            .any(|b| b.alias.eq_ignore_ascii_case(&a.alias))
        {
            p.attach.push(a.clone());
        }
    }
    Ok((
        Some(Model {
            path: model.path.clone(),
            query: p.query,
            script: p.script,
            attach: p.attach,
            fqn: model.fqn.clone(),
            sources: model.sources.clone(),
            seed_refs: model.seed_refs.clone(),
            deps: model.deps.clone(),
            template: model.template.clone(),
            sql: r.sql,
            config: model.config.clone(),
            parse_error: None,
            test: model.test.clone(),
        }),
        queried,
    ))
}

pub fn target_dir(project: &Project, sub: &str) -> PathBuf {
    project.root.join("target").join(sub)
}

pub struct Built {
    pub name: String,
    pub bin: PathBuf,
    pub cached: bool,
    pub size: u64,
}

/// Compiles all generated programs in parallel. A query is only recompiled
/// when its generated source (or the compiler flags) changed.
pub fn build(
    project: &Project,
    order: &[String],
    opts: &Options,
) -> Result<(Vec<Built>, Failures), String> {
    build_with_schemas(project, order, opts).map(|(b, f, _)| (b, f))
}

/// What `build_with_schemas` tells about a generated query.
pub struct GenInfo {
    pub schema: Schema,
    pub sql: String,
    pub has_query: bool,
    pub queried: bool,
}

/// `build`, also returning the result schema and the SQL of the queries
/// generated.
pub fn build_with_schemas(
    project: &Project,
    order: &[String],
    opts: &Options,
) -> Result<(Vec<Built>, Failures, BTreeMap<String, GenInfo>), String> {
    let (mut gens, mut failures) = generate(project, order)?;
    let schemas: BTreeMap<String, GenInfo> = gens
        .iter()
        .filter(|g| g.incremental_of.is_none())
        .map(|g| {
            let info = GenInfo {
                schema: g.schema.clone(),
                sql: g.sql.clone(),
                has_query: g.has_query,
                queried: g.queried,
            };
            (g.name.clone(), info)
        })
        .collect();
    let build_dir = target_dir(project, "build");
    let bin_dir = target_dir(project, "bin");
    for d in [&build_dir, &bin_dir] {
        std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    // Inlined queries have no program.
    gens.retain(|g| !g.inlined);
    if gens.is_empty() {
        return Ok((vec![], failures, schemas));
    }
    if project.publish_database().is_some() {
        gens.push(Generated {
            name: PUBLISH_BIN.into(),
            sql: String::new(),
            has_query: false,
            cpp: PUBLISH_CPP.into(),
            schema: Schema {
                cols: vec![],
                order: vec![],
            },
            plan: String::new(),
            inlined: false,
            incremental_of: None,
            queried: false,
        });
    }
    let rt = prepare_runtime(project, opts)?;
    let mut flags = opts.compile_flags();
    flags.extend(opts.link_flags());
    flags.extend(rt.link_args.iter().cloned());
    let stamp = format!(
        "// cxx: {} {}\n// runtime: {}\n",
        opts.cxx,
        flags.join(" "),
        rt.key
    );
    flags.extend(rt.pch_args.iter().cloned());
    flags.push("-I".into());
    flags.push(rt.dir.display().to_string());
    let objs = &rt.objs;
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<Result<Built, String>>>> =
        Mutex::new((0..gens.len()).map(|_| None).collect());
    std::thread::scope(|s| {
        for _ in 0..opts.jobs.max(1).min(gens.len().max(1)) {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                if i >= gens.len() {
                    break;
                }
                let g = &gens[i];
                // DuckDB's library (loaded by programs reading DuckDB files)
                // does not load into a static program: those link the C
                // library dynamically.
                let mut flags = flags.clone();
                let mut src = format!("{stamp}{}", g.cpp);
                let duck = g.cpp.contains("castql::duckdb_export(")
                    || g.cpp.contains("castql::duckdb_execute(")
                    || g.cpp.contains("json_serialize_sql_f");
                if duck && flags.iter().any(|f| f == "-static") {
                    flags.retain(|f| f != "-static");
                    flags.extend(["-static-libstdc++".into(), "-static-libgcc".into()]);
                    src = format!("// link: dynamic C library\n{src}");
                }
                let r = compile_one(&g.name, &src, &build_dir, &bin_dir, opts, &flags, objs);
                results.lock().unwrap()[i] = Some(r);
            });
        }
    });
    let mut built = vec![];
    for (g, r) in gens.iter().zip(results.into_inner().unwrap()) {
        match r.unwrap() {
            Ok(b) => built.push(b),
            Err(e) => {
                let name = g.incremental_of.as_ref().unwrap_or(&g.name);
                failures.insert(name.clone(), Failure::Error(e));
            }
        }
    }
    // Queries downstream of a C++ compile failure can't run either.
    for name in order {
        if !failures.contains_key(name) {
            if let Some(f) = upstream_failure(&failures, &project.models[name].deps) {
                failures.insert(name.clone(), f);
                built.retain(|b| &b.name != name);
            }
        }
    }
    Ok((built, failures, schemas))
}

fn compile_one(
    name: &str,
    src: &str,
    build_dir: &Path,
    bin_dir: &Path,
    opts: &Options,
    flags: &[String],
    runtime_objs: &[PathBuf],
) -> Result<Built, String> {
    let cpp = build_dir.join(format!("{name}.cpp"));
    let bin = bin_dir.join(name);
    let size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    if bin.is_file() && std::fs::read_to_string(&cpp).map_or(false, |old| old == src) {
        return Ok(Built {
            name: name.into(),
            size: size(&bin),
            bin,
            cached: true,
        });
    }
    std::fs::write(&cpp, src).map_err(|e| format!("{}: {e}", cpp.display()))?;
    let tmp = bin_dir.join(format!(".{name}.tmp"));
    let output = Command::new(&opts.cxx)
        .args(flags)
        .arg("-o")
        .arg(&tmp)
        .arg(&cpp)
        .args(runtime_objs)
        .args(opts.link_libs())
        .output()
        .map_err(|e| {
            format!(
                "cannot run C++ compiler `{}`: {e} (set CXX or --cxx)",
                opts.cxx
            )
        })?;
    if !output.status.success() {
        let _ = std::fs::remove_file(&cpp);
        let _ = std::fs::remove_file(&tmp);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let excerpt: Vec<&str> = stderr.lines().take(30).collect();
        return Err(format!(
            "{name}: C++ compilation failed (this is a bug in castql):\n{}",
            excerpt.join("\n")
        ));
    }
    std::fs::rename(&tmp, &bin).map_err(|e| format!("{}: {e}", bin.display()))?;
    Ok(Built {
        name: name.into(),
        size: size(&bin),
        bin,
        cached: false,
    })
}

/// Compiles the whole project and writes `target/castql_manifest.json`. Nodes that
/// fail to compile are recorded in the manifest with their error.
pub fn compile_project(
    project: &Project,
    opts: &Options,
) -> Result<(Manifest, Vec<Built>, Failures), String> {
    let order = project.execution_order(&[])?;
    let (built, failures, schemas) = build_with_schemas(project, &order, opts)?;
    let rel = |p: &Path| -> String {
        p.strip_prefix(&project.root)
            .unwrap_or(p)
            .to_string_lossy()
            .into_owned()
    };
    let mut manifest = Manifest::new();
    let mut compiled_sql: BTreeMap<String, String> = BTreeMap::new();
    for name in &order {
        let model = &project.models[name];
        let info = schemas.get(name);
        // A template parsed only when compiled: whether it has a result is
        // known from its compilation (if it compiled).
        let has_query = info.map_or(model.query.is_some(), |i| i.has_query);
        let output = project.output(name).filter(|_| has_query);
        // A file in target/out from before the query changed format (gained
        // or lost its readers, became inlined or external) is stale.
        for ext in ["csv", "parquet"] {
            let old = format!("{OUT_DIR}/{name}.{ext}");
            if output.as_ref().is_none_or(|(o, _)| *o != old) {
                let _ = std::fs::remove_file(project.root.join(old));
            }
        }
        let materialized = project
            .materialization(name)
            .map_or("table", |m| m.as_str())
            .to_string();
        let inlined = project.is_inlined(name);
        let format = output.as_ref().map(|(_, f)| match f {
            crate::source::Format::Parquet => "parquet".to_string(),
            _ => "csv".to_string(),
        });
        let output = output.map(|(o, _)| o);
        // The SQL compiled, written to target/compiled/.
        if let Some(GenInfo { sql, .. }) = info {
            compiled_sql.insert(name.clone(), crate::jinja::scrub_secrets(sql));
            // target/compiled/<project or package>/<file in it>.
            let mut path = target_dir(project, "compiled");
            let (package, file) = project.package_of(&model.path);
            if project.has_project_file {
                path.push(package);
            }
            path.push(file);
            let written = path
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|_| std::fs::write(&path, crate::jinja::scrub_secrets(sql)));
            written.map_err(|e| format!("{}: {e}", path.display()))?;
        }
        let columns = info
            .filter(|i| i.has_query)
            .map(|GenInfo { schema: s, .. }| {
                s.cols
                    .iter()
                    .map(|c| Column {
                        name: c.name.clone(),
                        ty: c.ty.sql_name(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let (error, skipped) = match failures.get(name) {
            Some(Failure::Error(e)) => (Some(crate::jinja::scrub_secrets(e)), None),
            Some(Failure::Skipped(d)) => (None, Some(d.clone())),
            Some(Failure::Deferred(_)) => (None, None),
            None => (None, None),
        };
        let deferred = match failures.get(name) {
            Some(Failure::Deferred(why)) => Some(crate::jinja::scrub_secrets(why)),
            _ => None,
        };
        let compile_at_run = deferred.is_some() || info.is_some_and(|i| i.queried);
        manifest.nodes.insert(
            name.clone(),
            Node {
                kind: if model.test.is_some() {
                    NodeKind::Test
                } else if project.materialization(name) == Ok(Materialized::Snapshot) {
                    NodeKind::Snapshot
                } else {
                    NodeKind::Model
                },
                path: model.path.to_string_lossy().into_owned(),
                fqn: model.fqn.clone(),
                tags: model
                    .config
                    .get("tags")
                    .map(crate::project_config::tag_list)
                    .unwrap_or_default(),
                deps: model.deps.iter().cloned().collect(),
                sources: model.sources.clone(),
                bin: built.iter().find(|b| &b.name == name).map(|b| rel(&b.bin)),
                bin_incremental: built
                    .iter()
                    .find(|b| b.name == incremental_bin(name))
                    .map(|b| rel(&b.bin)),
                materialized,
                inlined,
                compile_at_run,
                deferred,
                format,
                output,
                writes: project
                    .tables
                    .values()
                    .filter(|t| &t.owner == name)
                    .map(|t| t.path.clone())
                    .collect(),
                columns,
                config: model.config.clone(),
                test: model.test.clone(),
                error,
                skipped,
            },
        );
    }
    manifest.publish = project.publish_database().and_then(|database| {
        let bin = built.iter().find(|b| b.name == PUBLISH_BIN)?;
        Some(crate::manifest::Publish {
            database,
            schema: project.target.schema().to_string(),
            bin: rel(&bin.bin),
        })
    });
    manifest.save(&project.root)?;
    if project.has_project_file {
        crate::artifacts::write(
            project,
            &manifest,
            &compiled_sql,
            project.renderer.invocation_id(),
        )?;
    }
    Ok((manifest, built, failures))
}
