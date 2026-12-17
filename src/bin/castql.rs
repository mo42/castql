//! castql: runs a compiled project from `target/castql_manifest.json`, compiling it
//! first with `castqlc` when that is installed.

use castql::exec;
use castql::manifest::Manifest;
use std::path::{Path, PathBuf};
use std::process::{self, Command};

const USAGE: &str = "\
castql - run a project of SQL queries, each compiled to a native program

USAGE:
    castql <COMMAND> [OPTIONS] [SELECTOR...]

COMMANDS:
    run      Run the selected queries (models) in dependency order
    test     Run the data tests of the selection
    snapshot Run the selected snapshots (their rows' history)
    build    Run models and their tests; a failing test skips what is
             downstream of the model it tests
    ls       List the selected nodes in execution order

    Before running, castql compiles what changed with castqlc (found next
    to castql, else on PATH), unless --no-compile is given. The commands
    compile, graph, render, explain, emit and clean are passed on to castqlc.

SELECTORS (without any, every query is selected):
    name         the query; a folder (staging, or shop.staging); a path
                 (models/staging, models/x.sql); `*` and `?` match
    tag:t  path:p  file:f  fqn:f  package:p  config.<key>:v  source:s+
    +x  x+       x and everything upstream / downstream of it
    2+x+1        the same, to a depth
    @x           x, everything downstream, and everything upstream of that
    a b          a or b (in one argument; or several -s)
    a,b          a and b
    Queries that are not selected are not run: queries reading them use
    their output from an earlier run.

OPTIONS:
    -p, --project <DIR>     Project root (default: current directory; also
                            --project-dir)
    -s, --select <SEL>      Select queries (repeatable; same as SELECTOR)
        --exclude <SEL>     Leave queries out (repeatable)
    -j, --jobs <N>          Parallel jobs (default: CPU count; also --threads)
        -f, --full-refresh  Rebuild incremental models from scratch
        --no-publish        Do not copy the results into the profile's DuckDB
                            database (the DuckDB profile's `path`)
        --no-compile        Run target/castql_manifest.json as it is
        --vars <YAML>, -t/--target <NAME>, --profiles-dir <DIR>,
        --cxx <PATH>, --portable, --dynamic
                            Passed on to castqlc
    -h, --help              Show this help
";

const COMPILER_COMMANDS: [&str; 6] = ["compile", "graph", "render", "explain", "emit", "clean"];

struct Cli {
    command: String,
    project: PathBuf,
    select: Vec<String>,
    exclude: Vec<String>,
    jobs: usize,
    compile: bool,
    full_refresh: bool,
    no_publish: bool,
    /// Options passed on to castqlc.
    compiler_args: Vec<String>,
}

fn parse_args(args: &[String]) -> Result<Cli, String> {
    let mut args = args.iter().cloned();
    let mut cli = Cli {
        command: String::new(),
        project: PathBuf::from("."),
        select: vec![],
        exclude: vec![],
        jobs: std::thread::available_parallelism().map_or(4, |n| n.get()),
        compile: true,
        full_refresh: false,
        no_publish: false,
        compiler_args: vec![],
    };
    while let Some(a) = args.next() {
        let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
        match a.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                process::exit(0);
            }
            "-p" | "--project" | "--project-dir" => cli.project = PathBuf::from(value(&a)?),
            "-s" | "--select" | "-m" | "--models" => cli.select.push(value(&a)?),
            "--exclude" => cli.exclude.push(value(&a)?),
            "-j" | "--jobs" | "--threads" => {
                let v = value(&a)?;
                cli.jobs = v.parse().map_err(|_| "invalid --jobs value")?;
                cli.compiler_args.extend(["-j".to_string(), v]);
            }
            "--no-compile" => cli.compile = false,
            "--full-refresh" | "-f" => cli.full_refresh = true,
            "--no-publish" => cli.no_publish = true,
            "--cxx" | "--vars" | "-t" | "--target" | "--profiles-dir" => {
                let v = value(&a)?;
                cli.compiler_args.extend([a, v]);
            }
            "--portable" | "--dynamic" | "--static" => cli.compiler_args.push(a),
            s if s.starts_with('-') => return Err(format!("unknown option `{s}`")),
            _ if cli.command.is_empty() => cli.command = a,
            _ => cli.select.push(a),
        }
    }
    if cli.command.is_empty() {
        return Err("missing command".into());
    }
    Ok(cli)
}

/// castqlc: `$CASTQLC`, else next to this program, else on PATH.
fn find_castqlc() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("CASTQLC") {
        return Some(PathBuf::from(p));
    }
    let name = format!("castqlc{}", std::env::consts::EXE_SUFFIX);
    let sibling = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join(&name)));
    sibling.filter(|p| p.is_file()).or_else(|| {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|d| d.join(&name))
            .find(|p| p.is_file())
    })
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Compiler commands go to castqlc unchanged.
    if let Some(cmd) = args.iter().find(|a| !a.starts_with('-')) {
        if COMPILER_COMMANDS.contains(&cmd.as_str()) {
            let Some(castqlc) = find_castqlc() else {
                eprintln!("error: `{cmd}` needs castqlc, which is not installed");
                process::exit(2);
            };
            let status = Command::new(&castqlc).args(&args).status();
            match status {
                Ok(s) => process::exit(s.code().unwrap_or(1)),
                Err(e) => {
                    eprintln!("error: cannot run {}: {e}", castqlc.display());
                    process::exit(2);
                }
            }
        }
    }
    let cli = match parse_args(&args) {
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

/// Compiles the project with castqlc, if installed. Queries that fail to
/// compile are recorded in the manifest and reported when run.
fn compile(cli: &Cli, root: &Path) -> Result<(), String> {
    let Some(castqlc) = find_castqlc() else {
        if root.join(castql::manifest::MANIFEST_PATH).is_file() {
            return Ok(());
        }
        return Err(
            "castqlc is not installed and the project has no target/castql_manifest.json".into(),
        );
    };
    let status = Command::new(&castqlc)
        .args(["compile", "--quiet", "-p"])
        .arg(root)
        .args(&cli.compiler_args)
        .status()
        .map_err(|e| format!("cannot run {}: {e}", castqlc.display()))?;
    match status.code() {
        Some(0) | Some(1) => Ok(()),
        _ => Err("compilation failed".into()),
    }
}

/// Compiles the project again, for the nodes whose templates query what has
/// just run (see exec.rs), and returns the new manifest.
fn recompile(root: &Path, compiler_args: &[String]) -> Result<Manifest, String> {
    let castqlc = find_castqlc().ok_or("castqlc is not installed")?;
    let out = Command::new(&castqlc)
        .args(["compile", "--quiet", "-p"])
        .arg(root)
        .args(compiler_args)
        .output()
        .map_err(|e| format!("cannot run {}: {e}", castqlc.display()))?;
    match out.status.code() {
        Some(0) | Some(1) => Manifest::load(root),
        _ => Err(format!(
            "compiling again failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
    }
}

fn run(cli: &Cli) -> Result<(), String> {
    if !["run", "test", "snapshot", "build", "ls"].contains(&cli.command.as_str()) {
        return Err(format!("unknown command `{}`", cli.command));
    }
    let root = cli
        .project
        .canonicalize()
        .map_err(|e| format!("{}: {e}", cli.project.display()))?;
    if cli.compile {
        compile(cli, &root)?;
    }
    let manifest = Manifest::load(&root)?;
    use castql::manifest::NodeKind;
    let kinds: &[NodeKind] = match cli.command.as_str() {
        "run" => &[NodeKind::Model],
        "test" => &[NodeKind::Test],
        "snapshot" => &[NodeKind::Snapshot],
        _ => &[NodeKind::Model, NodeKind::Snapshot, NodeKind::Test],
    };
    let order = exec::plan(&manifest, &cli.select, &cli.exclude, kinds)?;
    match cli.command.as_str() {
        "ls" => {
            for name in &order {
                println!("{name}");
            }
            Ok(())
        }
        which => exec::run(
            &root,
            &manifest,
            &order,
            &exec::Options {
                jobs: cli.jobs,
                which: which.to_string(),
                full_refresh: cli.full_refresh,
                no_publish: cli.no_publish,
                recompile: cli.compile.then(|| {
                    let root = root.clone();
                    let args = cli.compiler_args.clone();
                    Box::new(move || recompile(&root, &args)) as Box<dyn Fn() -> _>
                }),
            },
        ),
    }
}
