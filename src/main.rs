mod binder;
mod codegen;
mod collate;
mod compiler;
mod dialect;
mod dml;
mod driver;
mod duckdb;
mod functions;
mod ir;
mod json;
mod minire;
mod mysql;
mod nested;
mod optimizer;
mod parquet;
mod postgres;
mod project;
mod source;
mod sqlite;
mod temporal;
mod types;
mod xlsx;

use driver::Options;
use project::Project;
use std::path::PathBuf;
use std::process;

const USAGE: &str = "\
castql - build and run pipelines of SQL queries, each compiled to a native program

USAGE:
    castql <COMMAND> [OPTIONS] [QUERY...]

COMMANDS:
    run      Build (if needed) and run queries in dependency order
    build    Compile queries into native binaries without running them
    graph    Show the dependency graph, execution order and output schemas
    explain  Print the optimized logical plan of one query
    emit     Print the generated C++ program of one query
    clean    Remove the target directory

    QUERY selects queries by name (or path to the .sql file); their upstream
    dependencies are always included. Without QUERY, all queries are selected.

OPTIONS:
    -p, --project <DIR>   Project root (default: current directory)
    -j, --jobs <N>        Parallel compile/run jobs (default: CPU count)
        --cxx <PATH>      C++ compiler (default: $CXX or c++)
        --portable        Do not optimize for the local CPU (-march=native)
        --dynamic         Link binaries dynamically (default: statically, when
                          the static C and C++ libraries are installed)
    -h, --help            Show this help
";

struct Cli {
    command: String,
    project: PathBuf,
    models: Vec<String>,
    opts: Options,
}

fn parse_args() -> Result<Cli, String> {
    let mut args = std::env::args().skip(1);
    let mut command = None;
    let mut project = PathBuf::from(".");
    let mut models = vec![];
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
            "-p" | "--project" => project = PathBuf::from(value(&a)?),
            "-j" | "--jobs" => {
                opts.jobs = value(&a)?.parse().map_err(|_| "invalid --jobs value")?
            }
            "--cxx" => opts.cxx = value(&a)?,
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
    })
}

fn main() {
    let cli = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}\n\n{USAGE}");
            process::exit(2);
        }
    };
    if let Err(e) = run(&cli) {
        eprintln!("error: {e}");
        process::exit(1);
    }
}

fn run(cli: &Cli) -> Result<(), String> {
    if cli.command == "clean" {
        let target = cli.project.join("target");
        for sub in ["build", "bin", "out"] {
            let d = target.join(sub);
            if d.is_dir() {
                std::fs::remove_dir_all(&d).map_err(|e| format!("{}: {e}", d.display()))?;
            }
        }
        return Ok(());
    }
    let project = Project::load(&cli.project)?;
    if project.models.is_empty() {
        return Err(format!(
            "no queries found in {} (expected queries/*.sql or *.sql)",
            project.root.display()
        ));
    }
    let order = project.execution_order(&cli.models)?;
    match cli.command.as_str() {
        "build" => {
            let start = std::time::Instant::now();
            let (built, failures) = driver::build(&project, &order, &cli.opts)?;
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
                "Built {} quer{} in {:.1}s",
                built.len(),
                if built.len() == 1 { "y" } else { "ies" },
                start.elapsed().as_secs_f64()
            );
            if failures.is_empty() {
                Ok(())
            } else {
                Err(format!(
                    "{} quer{} failed to build",
                    failures.len(),
                    if failures.len() == 1 { "y" } else { "ies" }
                ))
            }
        }
        "run" => driver::run(&project, &order, &cli.opts),
        "graph" => {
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
            Ok(())
        }
        "emit" | "explain" => {
            if cli.models.len() != 1 {
                return Err(format!("{} needs exactly one query", cli.command));
            }
            let (gens, failures) = driver::generate(&project, &order)?;
            let (name, _) = project::lookup(&project.models, &cli.models[0]).unwrap();
            let Some(g) = gens.iter().find(|g| &g.name == name) else {
                report_failures(&failures);
                return Err(format!("`{name}` could not be compiled"));
            };
            print!(
                "{}",
                if cli.command == "emit" {
                    &g.cpp
                } else {
                    &g.plan
                }
            );
            Ok(())
        }
        other => Err(format!("unknown command `{other}`")),
    }
}

fn report_failures(failures: &driver::Failures) {
    for (name, f) in failures {
        match f {
            driver::Failure::Error(e) => {
                eprintln!("ERROR {name}: {}", e.trim().replace('\n', "\n      "))
            }
            driver::Failure::Skipped(d) => eprintln!("SKIP  {name} (upstream `{d}` failed)"),
        }
    }
}
