//! The executor: runs compiled programs from the manifest, wave by wave.
//!
//! Uses only the manifest and the graph, never the compiler, so that a
//! compiled `target/` directory runs where no compiler is installed.

use crate::graph;
use crate::manifest::{Manifest, Node};
use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::process::Command;
use std::time::Instant;

pub struct Options {
    pub jobs: usize,
}

enum Outcome {
    Ok { rows: u64, ms: u128 },
    Failed(String),
    Skipped(String),
}

/// The selected nodes in execution order.
pub fn plan(m: &Manifest, select: &[String], exclude: &[String]) -> Result<Vec<String>, String> {
    let deps = m.deps();
    let chosen = crate::select::select(m, select, exclude)?;
    Ok(graph::topo_sort(&deps)?
        .into_iter()
        .filter(|n| chosen.contains(n))
        .collect())
}

/// Checks that the nodes `order` reads but does not run have left their
/// outputs from an earlier run.
fn check_upstream(root: &Path, m: &Manifest, order: &[String]) -> Result<(), String> {
    let chosen: BTreeSet<&str> = order.iter().map(|s| s.as_str()).collect();
    for name in order {
        for d in &m.nodes[name].deps {
            if chosen.contains(d.as_str()) {
                continue;
            }
            let up = &m.nodes[d];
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

/// Runs the nodes of `order` (in execution order). Independent nodes run
/// at the same time; a failing node causes the selected nodes downstream of
/// it to be skipped.
pub fn run(root: &Path, m: &Manifest, order: &[String], opts: &Options) -> Result<(), String> {
    check_upstream(root, m, order)?;
    let deps = m.deps();
    let total = order.len();
    let mut done = 0usize;
    let mut bad: HashSet<String> = HashSet::new();
    let (mut n_ok, mut n_err, mut n_skip) = (0, 0, 0);
    for wave in graph::waves(order, &deps) {
        let jobs = opts.jobs.max(1);
        for chunk in wave.chunks(jobs) {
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
                        let node = &m.nodes[name];
                        let failed_dep = node.deps.iter().find(|d| bad.contains(*d)).cloned();
                        s.spawn(move || {
                            let outcome = if let Some(e) = &node.error {
                                Outcome::Failed(e.clone())
                            } else if let Some(d) = node.skipped.clone().or(failed_dep) {
                                Outcome::Skipped(d)
                            } else {
                                execute(node, root, threads)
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

/// Runs a node's program in the project root. A program with a result
/// writes it to a temporary file next to its output, renamed into place on
/// success; it prints the number of rows written (or, for a script, the
/// rows its last statement affected).
fn execute(node: &Node, root: &Path, threads: Option<usize>) -> Outcome {
    let Some(bin) = &node.bin else {
        return Outcome::Failed("not compiled".into());
    };
    let bin = root.join(bin);
    let start = Instant::now();
    let mut cmd = Command::new(&bin);
    cmd.current_dir(root);
    if let Some(t) = threads {
        cmd.env("CASTQL_THREADS", t.to_string());
    }
    let dst = node.output.as_ref().map(|o| root.join(o));
    let tmp = dst.as_ref().map(|dst| {
        let name = dst.file_name().unwrap().to_string_lossy();
        dst.with_file_name(format!(".{name}.tmp"))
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
    Outcome::Ok { rows, ms }
}
