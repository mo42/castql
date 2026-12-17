//! castqlc: compiles a project into native programs and writes
//! `target/castql_manifest.json`, which `castql` runs.

use castql::driver::{self, Options};
use castql::project::{self, Project};
use castql::source;
use std::path::PathBuf;
use std::process;

const USAGE: &str = "\
castqlc - compile a project of SQL queries into native programs

USAGE:
    castqlc <COMMAND> [OPTIONS] [QUERY...]

COMMANDS:
    compile  Compile every query (what changed) and write target/castql_manifest.json,
             which `castql run` executes
    graph    Show the dependency graph, execution order and output schemas
    explain  Print the optimized logical plan of one query
    render   Print the SQL of one query, its Jinja rendered
    emit     Print the generated C++ program of one query
    clean    Remove the target directory

    QUERY selects queries by name (or path to the .sql file) for graph,
    render, explain and emit; their upstream dependencies are included.

OPTIONS:
    -p, --project <DIR>   Project root (default: current directory; also
                          --project-dir)
    -t, --target <NAME>   The profile's target (projects with a project file)
        --profiles-dir <DIR>
                          Where profiles.yml is (projects with a project file)
    -j, --jobs <N>        Parallel compile/run jobs (default: CPU count)
        --cxx <PATH>      C++ compiler (default: $CXX or c++)
        --portable        Do not optimize for the local CPU (-march=native)
        --dynamic         Link binaries dynamically (default: statically, when
                          the static C and C++ libraries are installed)
        --vars <YAML>     Values for var(), as a YAML (or JSON) mapping
    -q, --quiet           compile: print nothing but errors that stop it
    -h, --help            Show this help

EXIT STATUS:
    0 success, 1 some queries failed to compile (recorded in the manifest),
    2 usage error, 3 the project could not be compiled at all
";

/// Exit status when queries failed but the manifest was written.
const EXIT_FAILURES: i32 = 1;
const EXIT_USAGE: i32 = 2;
const EXIT_FATAL: i32 = 3;

struct Cli {
    command: String,
    project: PathBuf,
    models: Vec<String>,
    opts: Options,
    quiet: bool,
    vars: serde_json::Map<String, serde_json::Value>,
    target: Option<String>,
    profiles_dir: Option<PathBuf>,
}

fn parse_args() -> Result<Cli, String> {
    let mut args = std::env::args().skip(1);
    let mut command = None;
    let mut project = PathBuf::from(".");
    let mut models = vec![];
    let mut quiet = false;
    let mut vars = serde_json::Map::new();
    let mut target = None;
    let mut profiles_dir = None;
    let mut opts = Options {
        cxx: std::env::var("CXX").unwrap_or_else(|_| "c++".into()),
        native: true,
        static_link: true,
        jobs: std::thread::available_parallelism().map_or(4, |n| n.get()),
    };
    while let Some(a) = args.next() {
        let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
        match a.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                process::exit(0);
            }
            "-p" | "--project" | "--project-dir" => project = PathBuf::from(value(&a)?),
            "-j" | "--jobs" => {
                opts.jobs = value(&a)?.parse().map_err(|_| "invalid --jobs value")?
            }
            "--cxx" => opts.cxx = value(&a)?,
            "-q" | "--quiet" => quiet = true,
            "--vars" => match serde_norway::from_str(&value(&a)?) {
                Ok(serde_json::Value::Object(m)) => vars = m,
                _ => return Err("--vars needs a YAML mapping, such as '{day: 2024-01-01}'".into()),
            },
            "-t" | "--target" => target = Some(value(&a)?),
            "--profiles-dir" => profiles_dir = Some(PathBuf::from(value(&a)?)),
            "--portable" => opts.native = false,
            "--static" => opts.static_link = true,
            "--dynamic" => opts.static_link = false,
            s if s.starts_with('-') => return Err(format!("unknown option `{s}`")),
            _ if command.is_none() => command = Some(a),
            _ => models.push(a),
        }
    }
    let command = command.ok_or("missing command")?;
    // Accept paths to query files as well as query names.
    let models = models
        .into_iter()
        .map(|m| {
            if m.ends_with(".sql") {
                PathBuf::from(&m)
                    .file_stem()
                    .map_or(m.clone(), |s| s.to_string_lossy().to_string())
            } else {
                m
            }
        })
        .collect();
    Ok(Cli {
        command,
        project,
        models,
        opts,
        quiet,
        vars,
        target,
        profiles_dir,
    })
}

fn main() {
    let cli = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}\n\n{USAGE}");
            process::exit(EXIT_USAGE);
        }
    };
    match run(&cli) {
        Ok(0) => {}
        Ok(code) => process::exit(code),
        Err(e) => {
            eprintln!("error: {e}");
            process::exit(EXIT_FATAL);
        }
    }
}

/// Runs the command; returns the exit status (errors that stop the whole
/// command are `Err`).
fn run(cli: &Cli) -> Result<i32, String> {
    if cli.command == "clean" {
        let target = cli.project.join("target");
        for sub in ["build", "bin", "out"] {
            let d = target.join(sub);
            if d.is_dir() {
                std::fs::remove_dir_all(&d).map_err(|e| format!("{}: {e}", d.display()))?;
            }
        }
        let manifest = cli.project.join(castql::manifest::MANIFEST_PATH);
        if manifest.is_file() {
            std::fs::remove_file(&manifest).map_err(|e| format!("{}: {e}", manifest.display()))?;
        }
        return Ok(0);
    }
    let project = Project::load_with(
        &cli.project,
        project::LoadOptions {
            vars: cli.vars.clone(),
            target: cli.target.clone(),
            profiles_dir: cli.profiles_dir.clone(),
        },
    )?;
    if project.models.is_empty() {
        return Err(format!(
            "no queries found in {} (expected queries/*.sql or *.sql)",
            project.root.display()
        ));
    }
    match cli.command.as_str() {
        "compile" | "build" => {
            if !cli.models.is_empty() {
                return Err(format!(
                    "{} compiles the whole project; select queries when running them",
                    cli.command
                ));
            }
            let start = std::time::Instant::now();
            let (_, built, failures) = driver::compile_project(&project, &cli.opts)?;
            if !cli.quiet {
                for b in &built {
                    let state = if b.cached { "up to date" } else { "compiled" };
                    let bin = b.bin.strip_prefix(&project.root).unwrap_or(&b.bin);
                    println!(
                        "{:<28} {:>8} KiB  {state:<10}  {}",
                        b.name,
                        (b.size + 1023) / 1024,
                        bin.display()
                    );
                }
                report_failures(&failures);
                println!(
                    "Compiled {} quer{} in {:.1}s",
                    built.len(),
                    if built.len() == 1 { "y" } else { "ies" },
                    start.elapsed().as_secs_f64()
                );
            }
            Ok(if !failures.values().any(|f| f.is_error()) {
                0
            } else {
                EXIT_FAILURES
            })
        }
        "graph" => {
            let order = project.execution_order(&cli.models)?;
            let (gens, failures) = driver::generate(&project, &order)?;
            for (i, g) in gens.iter().enumerate() {
                let m = &project.models[&g.name];
                let deps: Vec<&str> = m.deps.iter().map(|d| d.as_str()).collect();
                println!("{:>3}. {}  ({})", i + 1, g.name, m.path.display());
                if !deps.is_empty() {
                    println!("       depends on: {}", deps.join(", "));
                }
                for t in project.tables.values().filter(|t| t.owner == g.name) {
                    println!(
                        "       writes: {} ({}, {})",
                        t.name,
                        t.path,
                        if t.format == source::Format::Parquet {
                            "Parquet"
                        } else {
                            "CSV"
                        }
                    );
                }
                if m.query.is_some() {
                    println!("       schema: {}", g.schema.describe());
                }
            }
            report_failures(&failures);
            Ok(if !failures.values().any(|f| f.is_error()) {
                0
            } else {
                EXIT_FAILURES
            })
        }
        "emit" | "explain" | "render" => {
            if cli.models.len() != 1 {
                return Err(format!("{} needs exactly one query", cli.command));
            }
            let order = project.execution_order(&cli.models)?;
            let (gens, failures) = driver::generate(&project, &order)?;
            let (name, _) = project::lookup(&project.models, &cli.models[0]).unwrap();
            let Some(g) = gens.iter().find(|g| &g.name == name) else {
                report_failures(&failures);
                return Err(format!("`{name}` could not be compiled"));
            };
            print!(
                "{}",
                match cli.command.as_str() {
                    "emit" => &g.cpp,
                    "render" => &g.sql,
                    _ => &g.plan,
                }
            );
            Ok(0)
        }
        other => Err(format!("unknown command `{other}`")),
    }
}

fn report_failures(failures: &driver::Failures) {
    for (name, f) in failures {
        match f {
            driver::Failure::Error(e) => {
                let e = driver::scrub_secrets(e);
                eprintln!("ERROR {name}: {}", e.trim().replace('\n', "\n      "))
            }
            driver::Failure::Skipped(d) => eprintln!("SKIP  {name} (upstream `{d}` failed)"),
            driver::Failure::Deferred(why) => {
                let why = driver::scrub_secrets(why);
                eprintln!(
                    "DEFER {name}: compiled when it runs ({})",
                    why.trim().replace('\n', "\n      ")
                )
            }
        }
    }
}
