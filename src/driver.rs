//! Turns queries into native binaries and executes them in dependency order.
//!
//! Artifacts live in `<root>/target/`:
//!   runtime/<key>/      the runtime header, precompiled header and object
//!                       files, built once per compiler and flags
//!   build/<query>.cpp   generated source (also the build cache key)
//!   bin/<query>         the compiled, single-purpose executable
//!   out/<query>.csv     the materialized result of the last run; queries
//!   out/<query>.parquet that other queries read are written as Parquet

use crate::compiler::{compile, Catalog};
use crate::project::{waves, Project};
use crate::types::Schema;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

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
    pub cpp: String,
    pub schema: Schema,
    pub plan: String,
}

/// Why a query could not be built or run.
#[derive(Clone)]
pub enum Failure {
    Error(String),
    /// An upstream query failed.
    Skipped(String),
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
    for name in &full {
        let model = &project.models[name];
        if let Some(d) = model.deps.iter().find(|d| failures.contains_key(*d)) {
            failures.insert(name.clone(), Failure::Skipped(d.clone()));
            continue;
        }
        let cat = Catalog {
            root: &project.root,
            models: &schemas,
            seeds: &project.seeds,
            out_dir: OUT_DIR,
            attach: &model.attach,
            tables: &tables,
        };
        match compile(name, model, &cat) {
            Ok(compiled) => {
                if model.query.is_some() {
                    schemas.insert(name.clone(), compiled.schema.clone());
                }
                tables.extend(compiled.tables);
                if order.contains(name) {
                    out.push(Generated {
                        name: name.clone(),
                        cpp: compiled.cpp,
                        schema: compiled.schema,
                        plan: compiled.plan,
                    });
                }
            }
            Err(e) => {
                failures.insert(
                    name.clone(),
                    Failure::Error(format!("{}: {e}", model.path.display())),
                );
            }
        }
    }
    Ok((out, failures))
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
    let (gens, mut failures) = generate(project, order)?;
    let build_dir = target_dir(project, "build");
    let bin_dir = target_dir(project, "bin");
    for d in [&build_dir, &bin_dir] {
        std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    if gens.is_empty() {
        return Ok((vec![], failures));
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
                failures.insert(g.name.clone(), Failure::Error(e));
            }
        }
    }
    // Queries downstream of a C++ compile failure can't run either.
    for name in order {
        if !failures.contains_key(name) {
            if let Some(d) = project.models[name]
                .deps
                .iter()
                .find(|d| failures.contains_key(*d))
            {
                failures.insert(name.clone(), Failure::Skipped(d.clone()));
                built.retain(|b| &b.name != name);
            }
        }
    }
    Ok((built, failures))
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

enum Outcome {
    Ok { rows: u64, ms: u128 },
    Failed(String),
    Skipped(String),
}

/// Executes built queries wave by wave; queries within a wave run in parallel.
/// A failing query causes everything downstream of it to be skipped.
pub fn run(project: &Project, order: &[String], opts: &Options) -> Result<(), String> {
    let (built, failures) = build(project, order, opts)?;
    let bins: BTreeMap<&str, &Built> = built.iter().map(|b| (b.name.as_str(), b)).collect();
    let out_dir = target_dir(project, "out");
    std::fs::create_dir_all(&out_dir).map_err(|e| format!("{}: {e}", out_dir.display()))?;
    let total = order.len();
    let mut done = 0usize;
    let mut bad: HashSet<String> = HashSet::new();
    let (mut n_ok, mut n_err, mut n_skip) = (0, 0, 0);
    for wave in waves(order, project) {
        let jobs = opts.jobs.max(1);
        for chunk in wave.chunks(jobs) {
            // Queries running at the same time share the cores (unless the
            // user chose a thread count).
            let threads = std::env::var_os("CASTQL_THREADS").is_none().then(|| {
                let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
                (cores / chunk.len()).max(1)
            });
            let outcomes: Vec<(String, Outcome)> = std::thread::scope(|s| {
                let handles: Vec<_> = chunk
                    .iter()
                    .map(|name| {
                        let failed_dep = project.models[name]
                            .deps
                            .iter()
                            .find(|d| bad.contains(*d))
                            .cloned();
                        let bin = bins.get(name.as_str()).map(|b| b.bin.clone());
                        let failure = failures.get(name).cloned();
                        let out_dir = &out_dir;
                        let root = &project.root;
                        // A script without a query has no result file.
                        let file = project.models[name]
                            .query
                            .is_some()
                            .then(|| project.output_file(name));
                        s.spawn(move || {
                            match failure {
                                Some(Failure::Error(e)) => {
                                    return (name.clone(), Outcome::Failed(e))
                                }
                                Some(Failure::Skipped(d)) => {
                                    return (name.clone(), Outcome::Skipped(d))
                                }
                                None => {}
                            }
                            if let Some(d) = failed_dep {
                                return (name.clone(), Outcome::Skipped(d));
                            }
                            let bin = bin.expect("built");
                            (
                                name.clone(),
                                execute(file.as_deref(), &bin, root, out_dir, threads),
                            )
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            for (name, outcome) in outcomes {
                done += 1;
                let prefix = format!("[{done}/{total}]");
                match outcome {
                    Outcome::Ok { rows, ms } => {
                        n_ok += 1;
                        println!("{prefix} OK    {name:<28} {rows:>10} rows  {ms:>6} ms");
                    }
                    Outcome::Failed(err) => {
                        n_err += 1;
                        bad.insert(name.clone());
                        println!(
                            "{prefix} ERROR {name}\n        {}",
                            err.trim().replace('\n', "\n        ")
                        );
                    }
                    Outcome::Skipped(dep) => {
                        n_skip += 1;
                        bad.insert(name.clone());
                        println!("{prefix} SKIP  {name:<28} (upstream `{dep}` failed)");
                    }
                }
            }
        }
    }
    println!("Done. OK={n_ok} ERROR={n_err} SKIP={n_skip}");
    if n_err > 0 || n_skip > 0 {
        Err(format!(
            "{} quer{} did not complete",
            n_err + n_skip,
            if n_err + n_skip == 1 { "y" } else { "ies" }
        ))
    } else {
        Ok(())
    }
}

/// Runs a query's binary, writing `out_dir/file` (CSV or Parquet, by its
/// extension), if the query has a result.
fn execute(
    file: Option<&str>,
    bin: &Path,
    root: &Path,
    out_dir: &Path,
    threads: Option<usize>,
) -> Outcome {
    let start = Instant::now();
    let mut cmd = Command::new(bin);
    cmd.current_dir(root);
    if let Some(t) = threads {
        cmd.env("CASTQL_THREADS", t.to_string());
    }
    let Some(file) = file else {
        // A script: it prints the rows its last statement affected.
        let output = match cmd.output() {
            Ok(o) => o,
            Err(e) => return Outcome::Failed(format!("cannot execute {}: {e}", bin.display())),
        };
        let ms = start.elapsed().as_millis();
        if !output.status.success() {
            let mut msg = String::from_utf8_lossy(&output.stderr).to_string();
            if msg.trim().is_empty() {
                msg = format!("exited with {}", output.status);
            }
            return Outcome::Failed(msg);
        }
        let rows = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .unwrap_or(0);
        return Outcome::Ok { rows, ms };
    };
    let tmp = out_dir.join(format!(".{file}.tmp"));
    let dst = out_dir.join(file);
    cmd.arg(&tmp);
    let output = match cmd.output() {
        Ok(o) => o,
        Err(e) => return Outcome::Failed(format!("cannot execute {}: {e}", bin.display())),
    };
    let ms = start.elapsed().as_millis();
    if !output.status.success() {
        let _ = std::fs::remove_file(&tmp);
        let mut msg = String::from_utf8_lossy(&output.stderr).to_string();
        if msg.trim().is_empty() {
            msg = format!("exited with {}", output.status);
        }
        return Outcome::Failed(msg);
    }
    if let Err(e) = std::fs::rename(&tmp, &dst) {
        return Outcome::Failed(format!("{}: {e}", dst.display()));
    }
    // The output in the other format, from before the query gained or lost
    // its readers, is stale.
    for ext in ["csv", "parquet"] {
        let other = dst.with_extension(ext);
        if other != dst {
            let _ = std::fs::remove_file(other);
        }
    }
    let rows = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .unwrap_or(0);
    Outcome::Ok { rows, ms }
}
