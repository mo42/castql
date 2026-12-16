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
pub const FORMAT_VERSION: u32 = 1;

#[derive(Serialize, Deserialize, Debug)]
pub struct Manifest {
    pub format_version: u32,
    /// The castql version that wrote it.
    pub castql_version: String,
    /// Nodes by name.
    pub nodes: BTreeMap<String, Node>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum NodeKind {
    Model,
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
    /// dbt's fully qualified name: `[project, folders…, name]`.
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
