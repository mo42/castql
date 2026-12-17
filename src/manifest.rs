//! `target/castql_manifest.json`: what `castqlc` compiled, for `castql` to run.
//!
//! The manifest is the whole interface between the compiler and the
//! executor. Paths in it are relative to the project root, which is the
//! working directory of every program.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

pub const MANIFEST_PATH: &str = "target/castql_manifest.json";
/// Bumped when the format changes incompatibly.
pub const FORMAT_VERSION: u32 = 2;

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Manifest {
    pub format_version: u32,
    /// The castql version that wrote it.
    pub castql_version: String,
    /// Nodes by name.
    pub nodes: BTreeMap<String, Node>,
    /// The DuckDB database the models' results are copied into after a run
    /// (a DuckDB profile's `path`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publish: Option<Publish>,
}

/// Where and how results are published (see `Manifest::publish`).
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Publish {
    /// The database file, relative to the project root (or absolute).
    pub database: String,
    /// The schema the tables are created in.
    pub schema: String,
    /// The program that runs SQL on it (target/bin/__castql_publish).
    pub bin: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum NodeKind {
    Model,
    /// A data test: its program writes the failing rows.
    Test,
    /// A snapshot: built with `castql snapshot` (and `build`).
    Snapshot,
}

/// How a test's result is judged.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct TestInfo {
    /// `error` or `warn`.
    pub severity: String,
    /// When the failures count as a warning, e.g. `!= 0`.
    pub warn_if: String,
    /// When they count as an error.
    pub error_if: String,
    /// Whether the program writes the failure count (a custom `fail_calc`)
    /// rather than the failing rows.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub counted: bool,
    /// The generic test (`not_null`), or `singular`.
    pub test_name: String,
    /// The package defining the generic test, if not the project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    /// The model (or `source.table`) a generic test is declared on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attached: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    /// The generic test's arguments (`values`, `to`, `field`).
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub args: serde_json::Map<String, serde_json::Value>,
}

impl TestInfo {
    /// Whether `failures` meets a condition such as `!= 0` or `>10`.
    pub fn meets(cond: &str, failures: f64) -> Result<bool, String> {
        let c = cond.trim();
        let ops = ["!=", "<>", ">=", "<=", "==", ">", "<", "="];
        let op = ops
            .iter()
            .find(|op| c.starts_with(**op))
            .ok_or_else(|| format!("cannot read the test condition `{cond}`"))?;
        let n: f64 = c[op.len()..]
            .trim()
            .parse()
            .map_err(|_| format!("cannot read the test condition `{cond}`"))?;
        Ok(match *op {
            "!=" | "<>" => failures != n,
            ">=" => failures >= n,
            "<=" => failures <= n,
            ">" => failures > n,
            "<" => failures < n,
            _ => failures == n,
        })
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Column {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: String,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Node {
    pub kind: NodeKind,
    /// The source file.
    pub path: String,
    /// The fully qualified name: `[project, folders…, name]`.
    #[serde(default)]
    pub fqn: Vec<String>,
    /// Its tags (from `config`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// The nodes this node reads.
    pub deps: Vec<String>,
    /// The sources it reads, as `source.table`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
    /// The program; absent when the node did not compile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bin: Option<String>,
    /// An incremental model's program for runs on top of its previous
    /// output (the other runs use `bin`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bin_incremental: Option<String>,
    /// The materialization: table, view, ephemeral, incremental, external,
    /// snapshot.
    #[serde(default = "table")]
    pub materialized: String,
    /// Inlined into the models that read it (a view or ephemeral model): it
    /// has no program and no output.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inlined: bool,
    /// Its template runs queries when compiled (`run_query`): castql
    /// compiles it again just before running it, after what it reads.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub compile_at_run: bool,
    /// Why it could not be compiled yet (its template queries what is not
    /// built yet): castql compiles it when it runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred: Option<String>,
    /// The output's format: csv or parquet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// The file the program writes its result to (passed as its argument);
    /// absent for a script without a final query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// Table files a script writes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub writes: Vec<String>,
    /// The result's columns.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<Column>,
    /// The values given to `config()` in its template.
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub config: serde_json::Map<String, serde_json::Value>,
    /// For a test: how its result is judged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test: Option<TestInfo>,
    /// Why the node did not compile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The upstream node whose failure kept this one from compiling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
}

impl Manifest {
    pub fn new() -> Manifest {
        Manifest {
            format_version: FORMAT_VERSION,
            castql_version: env!("CARGO_PKG_VERSION").to_string(),
            nodes: BTreeMap::new(),
            publish: None,
        }
    }

    pub fn load(root: &Path) -> Result<Manifest, String> {
        let path = root.join(MANIFEST_PATH);
        let text = std::fs::read_to_string(&path).map_err(|e| {
            format!(
                "{}: {e} (compile the project with `castqlc compile` first)",
                path.display()
            )
        })?;
        let m: Manifest =
            serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        if m.format_version != FORMAT_VERSION {
            return Err(format!(
                "{}: format version {} (written by castqlc {}), expected {FORMAT_VERSION}: recompile the project",
                path.display(),
                m.format_version,
                m.castql_version
            ));
        }
        Ok(m)
    }

    /// Writes the manifest under a temporary name and renames it into place.
    pub fn save(&self, root: &Path) -> Result<(), String> {
        let path = root.join(MANIFEST_PATH);
        let dir = path.parent().unwrap();
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let tmp = dir.join(format!(".manifest.{}.tmp", std::process::id()));
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, text + "\n").map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// The dependency graph, for the functions in `graph`.
    pub fn deps(&self) -> BTreeMap<&str, Vec<&str>> {
        self.nodes
            .iter()
            .map(|(n, node)| (n.as_str(), node.deps.iter().map(|d| d.as_str()).collect()))
            .collect()
    }
}

impl Default for Manifest {
    fn default() -> Self {
        Manifest::new()
    }
}

/// `YYYY-MM-DDTHH:MM:SS+00:00` for seconds since the epoch.
pub fn utc_timestamp(secs: u64) -> String {
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}+00:00",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn table() -> String {
    "table".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps() {
        assert_eq!(utc_timestamp(0), "1970-01-01T00:00:00+00:00");
        assert_eq!(utc_timestamp(1709251199), "2024-02-29T23:59:59+00:00");
    }

    #[test]
    fn test_conditions() {
        assert!(TestInfo::meets("!= 0", 2.0).unwrap());
        assert!(!TestInfo::meets("!=0", 0.0).unwrap());
        assert!(TestInfo::meets(">10", 11.0).unwrap());
        assert!(!TestInfo::meets(">= 10", 9.0).unwrap());
        assert!(TestInfo::meets("= 3", 3.0).unwrap());
        assert!(TestInfo::meets("bogus", 1.0).is_err());
    }
}
