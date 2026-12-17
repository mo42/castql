//! The executor: runs compiled programs from the manifest, wave by wave.
//!
//! Uses only the manifest and the graph, never the compiler, so that a
//! compiled `target/` directory runs where no compiler is installed.

use crate::graph;
use crate::manifest::{Manifest, Node, NodeKind, TestInfo};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::process::Command;
use std::time::Instant;

pub struct Options {
    pub jobs: usize,
    /// The command, for run_results.json (`run`, `test`, `build`).
    pub which: String,
    /// Rebuild incremental models from scratch (`--full-refresh`).
    pub full_refresh: bool,
    /// Do not copy results into the target's DuckDB database.
    pub no_publish: bool,
    /// Compiles the project again (castqlc) and returns the new manifest:
    /// for the nodes whose templates query what runs before them
    /// (`compile_at_run`). None with `--no-compile`.
    pub recompile: Option<Box<dyn Fn() -> Result<Manifest, String>>>,
}

enum Outcome {
    Ok {
        rows: u64,
        ms: u128,
        /// An incremental model's run on top of its previous output.
        incremental: bool,
    },
    /// A view or ephemeral model: inlined into its readers.
    Inlined,
    /// A test: its failures and how they were judged.
    Test {
        failures: f64,
        status: TestStatus,
        ms: u128,
    },
    Failed(String),
    Skipped(String),
}

#[derive(Clone, Copy, PartialEq)]
enum TestStatus {
    Pass,
    Warn,
    Fail,
}

/// The selected nodes of the given kinds, in execution order. With
/// "eager" indirect selection, the tests of selected models are selected
/// too, unless excluded (or one of the nodes they test is).
pub fn plan(
    m: &Manifest,
    select: &[String],
    exclude: &[String],
    kinds: &[NodeKind],
) -> Result<Vec<String>, String> {
    let deps = m.deps();
    let mut chosen = crate::select::select(m, select, exclude)?;
    if kinds.contains(&NodeKind::Test) && !select.is_empty() {
        let excluded = crate::select::matching(m, exclude)?;
        for (name, node) in &m.nodes {
            if node.kind == NodeKind::Test
                && !excluded.contains(name)
                && node.deps.iter().any(|d| chosen.contains(d))
                && !node.deps.iter().any(|d| excluded.contains(d))
            {
                chosen.insert(name.clone());
            }
        }
    }
    Ok(graph::topo_sort(&deps)?
        .into_iter()
        .filter(|n| chosen.contains(n) && kinds.contains(&m.nodes[n].kind))
        .collect())
}

/// The dependencies to run `order` by: the manifest's, and (in `build`)
/// a model also waits for the tests of the models it reads, when
/// everything such a test reads is upstream of the model (so no cycle can
/// form).
fn run_deps(m: &Manifest, order: &[String]) -> BTreeMap<String, Vec<String>> {
    let in_order: HashSet<&str> = order.iter().map(|s| s.as_str()).collect();
    let mut deps: BTreeMap<String, Vec<String>> = order
        .iter()
        .map(|n| (n.clone(), m.nodes[n].deps.clone()))
        .collect();
    let mut ancestors: HashMap<String, BTreeSet<String>> = HashMap::new();
    fn ancestors_of(
        m: &Manifest,
        n: &str,
        memo: &mut HashMap<String, BTreeSet<String>>,
    ) -> BTreeSet<String> {
        if let Some(a) = memo.get(n) {
            return a.clone();
        }
        let mut out = BTreeSet::new();
        for d in m.nodes.get(n).map(|x| x.deps.as_slice()).unwrap_or(&[]) {
            out.insert(d.clone());
            out.extend(ancestors_of(m, d, memo));
        }
        memo.insert(n.to_string(), out.clone());
        out
    }
    for t in order.iter().filter(|n| m.nodes[*n].kind == NodeKind::Test) {
        let parents = &m.nodes[t].deps;
        for c in order {
            let node = &m.nodes[c];
            if node.kind == NodeKind::Test
                || parents.contains(c)
                || !node.deps.iter().any(|d| parents.contains(d))
            {
                continue;
            }
            let up = ancestors_of(m, c, &mut ancestors);
            if parents.iter().all(|p| up.contains(p)) && in_order.contains(t.as_str()) {
                deps.get_mut(c).unwrap().push(t.clone());
            }
        }
    }
    deps
}

/// Checks that the nodes `order` reads but does not run have left their
/// outputs from an earlier run.
fn check_upstream(root: &Path, m: &Manifest, order: &[String]) -> Result<(), String> {
    let chosen: BTreeSet<&str> = order.iter().map(|s| s.as_str()).collect();
    for name in order {
        // What it reads, through the inlined queries it reads.
        let mut todo: Vec<&String> = m.nodes[name].deps.iter().collect();
        let mut seen = BTreeSet::new();
        while let Some(d) = todo.pop() {
            if chosen.contains(d.as_str()) || !seen.insert(d) {
                continue;
            }
            let up = &m.nodes[d];
            if up.inlined {
                todo.extend(&up.deps);
                continue;
            }
            if let Some(f) = up
                .output
                .iter()
                .chain(&up.writes)
                .find(|f| !root.join(f).exists())
            {
                return Err(format!(
                    "`{name}` reads `{d}`, which is not selected and has no output yet ({f}): \
                     run it first, or select `+{name}`"
                ));
            }
        }
    }
    Ok(())
}

/// How a test's failures are judged (`error_if` for severity
/// error, then `warn_if`).
fn judge(t: &TestInfo, failures: f64) -> Result<TestStatus, String> {
    if t.severity == "error" && TestInfo::meets(&t.error_if, failures)? {
        Ok(TestStatus::Fail)
    } else if TestInfo::meets(&t.warn_if, failures)? {
        Ok(TestStatus::Warn)
    } else {
        Ok(TestStatus::Pass)
    }
}

/// One line of run_results.json.
struct RunResult {
    name: String,
    status: &'static str,
    seconds: f64,
    message: String,
    failures: Option<f64>,
}

/// Runs the nodes of `order` (in execution order). Independent nodes run
/// at the same time; a failing node (or failing test) causes the selected
/// nodes downstream of it to be skipped.
pub fn run(root: &Path, m: &Manifest, order: &[String], opts: &Options) -> Result<(), String> {
    check_upstream(root, m, order)?;
    let started = Instant::now();
    let deps_owned = run_deps(m, order);
    let deps: BTreeMap<&str, Vec<&str>> = deps_owned
        .iter()
        .map(|(n, d)| (n.as_str(), d.iter().map(|s| s.as_str()).collect()))
        .collect();
    let in_order: BTreeMap<&str, Vec<&str>> = deps
        .iter()
        .map(|(n, d)| {
            let d = d.iter().copied().filter(|x| deps.contains_key(x)).collect();
            (*n, d)
        })
        .collect();
    let order = graph::topo_sort(&in_order)?;
    let total = order.len();
    let mut done = 0usize;
    let mut bad: HashSet<String> = HashSet::new();
    let mut results: Vec<RunResult> = vec![];
    // The models whose results are copied into the target database.
    let mut publish: Vec<String> = vec![];
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    // The manifest as of now: compiled again before the nodes whose
    // templates query what runs before them.
    let mut cur = m.clone();
    for wave in graph::waves(&order, &in_order) {
        let jobs = opts.jobs.max(1);
        for chunk in wave.chunks(jobs) {
            let mut compile_errors: BTreeMap<String, String> = BTreeMap::new();
            let pending: Vec<&String> = chunk
                .iter()
                .filter(|n| {
                    let node = &cur.nodes[*n];
                    (node.compile_at_run || node.deferred.is_some())
                        && !deps[n.as_str()].iter().any(|d| bad.contains(*d))
                })
                .collect();
            if !pending.is_empty() {
                match &opts.recompile {
                    Some(f) => match f() {
                        Ok(new) => cur = new,
                        Err(e) => {
                            for n in &pending {
                                compile_errors.insert((*n).clone(), e.clone());
                            }
                        }
                    },
                    None => {
                        for n in pending.iter().filter(|n| cur.nodes[**n].deferred.is_some()) {
                            compile_errors.insert(
                                (*n).clone(),
                                "its template queries what runs before it, so it is compiled when it runs (not with --no-compile)".into(),
                            );
                        }
                    }
                }
            }
            let cur = &cur;
            let compile_errors = &compile_errors;
            // Nodes running at the same time share the cores (unless the
            // user chose a thread count).
            let threads = std::env::var_os("CASTQL_THREADS").is_none().then(|| {
                let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
                (cores / chunk.len()).max(1)
            });
            let outcomes: Vec<(String, Outcome)> = std::thread::scope(|s| {
                let handles: Vec<_> = chunk
                    .iter()
                    .map(|name| {
                        let node = &cur.nodes[name];
                        let failed_dep = deps[name.as_str()]
                            .iter()
                            .find(|d| bad.contains(**d))
                            .map(|d| d.to_string());
                        let full_refresh = opts.full_refresh;
                        s.spawn(move || {
                            let outcome = if let Some(e) = compile_errors.get(name) {
                                Outcome::Failed(e.clone())
                            } else if let Some(e) = &node.error {
                                Outcome::Failed(e.clone())
                            } else if let Some(why) =
                                node.deferred.as_ref().filter(|_| failed_dep.is_none())
                            {
                                Outcome::Failed(why.clone())
                            } else if let Some(d) = node.skipped.clone().or(failed_dep) {
                                Outcome::Skipped(d)
                            } else if node.inlined {
                                Outcome::Inlined
                            } else {
                                execute(node, root, threads, full_refresh)
                            };
                            (name.clone(), outcome)
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            for (name, outcome) in outcomes {
                done += 1;
                let prefix = format!("[{done}/{total}]");
                let mut result = RunResult {
                    name: name.clone(),
                    status: "success",
                    seconds: 0.0,
                    message: String::new(),
                    failures: None,
                };
                match outcome {
                    Outcome::Ok {
                        rows,
                        ms,
                        incremental,
                    } => {
                        *counts.entry("OK").or_default() += 1;
                        let how = if incremental { " (incremental)" } else { "" };
                        if cur.nodes[&name].kind != NodeKind::Test {
                            publish.push(name.clone());
                        }
                        println!("{prefix} OK    {name:<28} {rows:>10} rows  {ms:>6} ms{how}");
                        result.seconds = ms as f64 / 1000.0;
                        result.message = format!("OK {rows}");
                    }
                    Outcome::Inlined => {
                        *counts.entry("OK").or_default() += 1;
                        let what = &cur.nodes[&name].materialized;
                        println!("{prefix} OK    {name:<28} inlined ({what})");
                        result.message = format!("inlined ({what})");
                    }
                    Outcome::Test {
                        failures,
                        status,
                        ms,
                    } => {
                        let (word, st) = match status {
                            TestStatus::Pass => ("PASS", "pass"),
                            TestStatus::Warn => ("WARN", "warn"),
                            TestStatus::Fail => ("FAIL", "fail"),
                        };
                        *counts.entry(word).or_default() += 1;
                        if status == TestStatus::Fail {
                            bad.insert(name.clone());
                        }
                        let what = if status == TestStatus::Pass {
                            String::new()
                        } else {
                            format!("{failures} failures")
                        };
                        println!("{prefix} {word:<5} {name:<28} {what:>15}  {ms:>6} ms");
                        result.status = st;
                        result.seconds = ms as f64 / 1000.0;
                        result.failures = Some(failures);
                        result.message = if status == TestStatus::Pass {
                            String::new()
                        } else {
                            format!("Got {failures} results")
                        };
                    }
                    Outcome::Failed(err) => {
                        *counts.entry("ERROR").or_default() += 1;
                        bad.insert(name.clone());
                        println!(
                            "{prefix} ERROR {name}\n        {}",
                            err.trim().replace('\n', "\n        ")
                        );
                        result.status = "error";
                        result.message = err.trim().to_string();
                    }
                    Outcome::Skipped(dep) => {
                        *counts.entry("SKIP").or_default() += 1;
                        bad.insert(name.clone());
                        println!("{prefix} SKIP  {name:<28} (upstream `{dep}` failed)");
                        result.status = "skipped";
                        result.message = format!("upstream `{dep}` failed");
                    }
                }
                results.push(result);
            }
        }
    }
    let n = |k: &str| counts.get(k).copied().unwrap_or(0);
    let mut summary = format!("Done. OK={}", n("OK"));
    if cur.nodes.values().any(|x| x.kind == NodeKind::Test) && opts.which != "run" {
        summary += &format!(" PASS={} WARN={} FAIL={}", n("PASS"), n("WARN"), n("FAIL"));
    }
    summary += &format!(" ERROR={} SKIP={}", n("ERROR"), n("SKIP"));
    println!("{summary}");
    write_run_results(
        root,
        m,
        &results,
        started.elapsed().as_secs_f64(),
        &opts.which,
    )?;
    if let Some(p) = m
        .publish
        .as_ref()
        .filter(|_| !opts.no_publish && !publish.is_empty())
    {
        publish_results(root, &cur, p, &publish)?;
    }
    let failed = n("ERROR") + n("SKIP") + n("FAIL");
    if failed > 0 {
        Err(format!(
            "{failed} node{} did not succeed",
            if failed == 1 { "" } else { "s" }
        ))
    } else {
        Ok(())
    }
}

/// Copies the results of `names` into the target's DuckDB database, as
/// the DuckDB profile expects them: tables, and views over external files.
fn publish_results(
    root: &Path,
    m: &Manifest,
    p: &crate::manifest::Publish,
    names: &[String],
) -> Result<(), String> {
    let q = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    let lit = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let schema = q(&p.schema);
    let mut drops = String::new();
    let mut sql = format!("CREATE SCHEMA IF NOT EXISTS {schema};\n");
    for name in names {
        let node = &m.nodes[name];
        let Some(out) = &node.output else { continue };
        let external = node.materialized == "external";
        // A view over an external file names it as the model does.
        let file = if external {
            out.clone()
        } else {
            root.join(out).to_string_lossy().into_owned()
        };
        let read = if node.format.as_deref() == Some("parquet") {
            format!("read_parquet({})", lit(&file))
        } else {
            let cols: Vec<String> = node
                .columns
                .iter()
                .map(|c| format!("{}: {}", lit(&c.name), lit(&c.ty)))
                .collect();
            format!(
                "read_csv({}, header = true, auto_detect = false, columns = {{{}}})",
                lit(&file),
                cols.join(", ")
            )
        };
        let target = format!("{schema}.{}", q(name));
        let kind = if external { "VIEW" } else { "TABLE" };
        drops += &format!("#drop\t{}\t{name}\n", p.schema);
        sql += &format!("CREATE {kind} {target} AS SELECT * FROM {read};\n");
    }
    let sql = drops + &sql;
    let start = Instant::now();
    let mut child = Command::new(root.join(&p.bin))
        .arg(&p.database)
        .current_dir(root)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run {}: {e}", p.bin))?;
    {
        use std::io::Write;
        let mut stdin = child.stdin.take().unwrap();
        stdin
            .write_all(sql.as_bytes())
            .map_err(|e| format!("{}: {e}", p.bin))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("{}: {e}", p.bin))?;
    if !out.status.success() {
        return Err(format!(
            "publishing to {} failed (--no-publish skips it): {}",
            p.database,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    println!(
        "Published {} model{} to {} ({} ms)",
        names.len(),
        if names.len() == 1 { "" } else { "s" },
        p.database,
        start.elapsed().as_millis()
    );
    Ok(())
}

/// Writes target/run_results.json (run results schema v6).
fn write_run_results(
    root: &Path,
    m: &Manifest,
    results: &[RunResult],
    elapsed: f64,
    which: &str,
) -> Result<(), String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let unique_id = |name: &str| {
        let node = &m.nodes[name];
        let kind = match node.kind {
            NodeKind::Model => "model",
            NodeKind::Test => "test",
            NodeKind::Snapshot => "snapshot",
        };
        let project = node.fqn.first().map_or("castql", |p| p.as_str());
        format!("{kind}.{project}.{name}")
    };
    let json = serde_json::json!({
        "metadata": {
            "dbt_schema_version": "https://schemas.getdbt.com/dbt/run-results/v6.json",
            "dbt_version": "1.9.0",
            "generated_at": crate::manifest::utc_timestamp(now.as_secs()),
            "invocation_id": format!("{:016x}{:08x}", now.as_nanos() as u64, std::process::id()),
            "env": {},
        },
        "results": results.iter().map(|r| serde_json::json!({
            "unique_id": unique_id(&r.name),
            "status": r.status,
            "timing": [],
            "thread_id": "Thread-1",
            "execution_time": r.seconds,
            "adapter_response": {},
            "message": r.message,
            "failures": r.failures,
        })).collect::<Vec<_>>(),
        "elapsed_time": elapsed,
        "args": {"which": which},
    });
    let path = root.join("target/run_results.json");
    let text = serde_json::to_string_pretty(&json).map_err(|e| e.to_string())?;
    std::fs::write(&path, text + "\n").map_err(|e| format!("{}: {e}", path.display()))
}

/// Runs a node's program in the project root. A program with a result
/// writes it to a temporary file next to its output, renamed into place on
/// success; it prints the number of rows written (or, for a script, the
/// rows its last statement affected).
fn execute(node: &Node, root: &Path, threads: Option<usize>, full_refresh: bool) -> Outcome {
    let dst = node.output.as_ref().map(|o| root.join(o));
    // An incremental model builds on its previous output, if it has one
    // (a snapshot always: --full-refresh does not rebuild snapshots).
    let full_refresh = full_refresh && node.kind != NodeKind::Snapshot;
    let incremental =
        !full_refresh && node.bin_incremental.is_some() && dst.as_ref().is_some_and(|d| d.exists());
    let bin = if incremental {
        &node.bin_incremental
    } else {
        &node.bin
    };
    let Some(bin) = bin else {
        return Outcome::Failed("not compiled".into());
    };
    let bin = root.join(bin);
    let start = Instant::now();
    let mut cmd = Command::new(&bin);
    cmd.current_dir(root);
    if let Some(t) = threads {
        cmd.env("CASTQL_THREADS", t.to_string());
    }
    // The program writes Parquet when its output path ends in
    // `.parquet.tmp`.
    let tmp = dst.as_ref().map(|dst| {
        let name = dst.file_name().unwrap().to_string_lossy();
        let format = node.format.as_deref().unwrap_or("csv");
        if name.to_ascii_lowercase().ends_with(&format!(".{format}")) {
            dst.with_file_name(format!(".{name}.tmp"))
        } else {
            dst.with_file_name(format!(".{name}.{format}.tmp"))
        }
    });
    if let Some(tmp) = &tmp {
        let dir = tmp.parent().unwrap();
        if let Err(e) = std::fs::create_dir_all(dir) {
            return Outcome::Failed(format!("{}: {e}", dir.display()));
        }
        cmd.arg(tmp);
    }
    let output = match cmd.output() {
        Ok(o) => o,
        Err(e) => return Outcome::Failed(format!("cannot execute {}: {e}", bin.display())),
    };
    let ms = start.elapsed().as_millis();
    if !output.status.success() {
        if let Some(tmp) = &tmp {
            let _ = std::fs::remove_file(tmp);
        }
        let mut msg = String::from_utf8_lossy(&output.stderr).to_string();
        if msg.trim().is_empty() {
            msg = format!("exited with {}", output.status);
        }
        return Outcome::Failed(msg);
    }
    if let (Some(tmp), Some(dst)) = (&tmp, &dst) {
        if let Err(e) = std::fs::rename(tmp, dst) {
            return Outcome::Failed(format!("{}: {e}", dst.display()));
        }
    }
    let rows = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .unwrap_or(0);
    let Some(test) = &node.test else {
        return Outcome::Ok {
            rows,
            ms,
            incremental,
        };
    };
    // A custom fail_calc: the program wrote the count.
    let failures = if test.counted {
        let text = dst
            .as_ref()
            .and_then(|d| std::fs::read_to_string(d).ok())
            .unwrap_or_default();
        text.lines()
            .nth(1)
            .and_then(|l| l.trim().parse().ok())
            .unwrap_or(0.0)
    } else {
        rows as f64
    };
    match judge(test, failures) {
        Ok(status) => Outcome::Test {
            failures,
            status,
            ms,
        },
        Err(e) => Outcome::Failed(e),
    }
}
