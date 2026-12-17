//! target/manifest.json (manifest schema v12), for the tools that read a
//! project's manifest: documentation sites, lineage, data catalogs, state
//! comparison.
//!
//! The nodes are castql's queries, snapshots, data tests and seeds, with
//! the project's sources. Its unique ids are castql's (as in
//! run_results.json): a generic test's has no hash suffix.

use crate::manifest::{Manifest, NodeKind};
use crate::project::{Materialized, Project};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::Path;

pub const PATH: &str = "target/manifest.json";

fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

/// Writes target/manifest.json: `compiled` is the SQL compiled per node.
pub fn write(
    project: &Project,
    m: &Manifest,
    compiled: &BTreeMap<String, String>,
    invocation_id: &str,
) -> Result<(), String> {
    let pkg = project.name.as_str();
    let database = project.target.database().to_string();
    let schema = project.target.schema().to_string();
    let relation = |name: &str| format!("{}.{}.{}", quote(&database), quote(&schema), quote(name));
    let kind = |name: &str| match m.nodes.get(name).map(|n| n.kind) {
        Some(NodeKind::Test) => "test",
        Some(NodeKind::Snapshot) => "snapshot",
        _ if project.models[name].test.is_some() => "test",
        _ if project.materialization(name) == Ok(Materialized::Snapshot) => "snapshot",
        _ => "model",
    };
    let package = |path: &std::path::Path| project.package_of(path).0.to_string();
    let model_id = |name: &str| {
        format!(
            "{}.{}.{name}",
            kind(name),
            package(&project.models[name].path)
        )
    };
    let seed_id = |name: &str| format!("seed.{}.{name}", package(&project.seeds[name]));
    let sources = project.renderer.sources();
    let source_package = |s: &str, t: &str| {
        (sources.get(&(s.to_string(), t.to_string())))
            .map_or(pkg.to_string(), |x| package(Path::new(&x.file)))
    };
    let source_id = |s: &str, t: &str| format!("source.{}.{s}.{t}", source_package(s, t));

    let mut nodes = Map::new();
    let mut parents: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, model) in &project.models {
        let uid = model_id(name);
        let raw = model.template.clone().unwrap_or_else(|| model.sql.clone());
        let mut depends: Vec<String> = model.deps.iter().map(|d| model_id(d)).collect();
        depends.extend(model.seed_refs.iter().map(|s| seed_id(s)));
        depends.extend(model.sources.iter().filter_map(|s| {
            let (s, t) = s.split_once('.')?;
            Some(source_id(s, t))
        }));
        depends.sort();
        depends.dedup();
        parents.insert(uid.clone(), depends.clone());
        let mut refs: Vec<Value> = (model.deps.iter().chain(&model.seed_refs))
            .map(|d| json!({"name": d, "package": null, "version": null}))
            .collect();
        refs.sort_by_key(|r| r["name"].as_str().unwrap_or("").to_string());
        let source_pairs: Vec<Value> = (model.sources.iter())
            .filter_map(|s| s.split_once('.'))
            .map(|(s, t)| json!([s, t]))
            .collect();
        let node = m.nodes.get(name);
        let materialized = match kind(name) {
            "test" => "test".to_string(),
            "snapshot" => "snapshot".to_string(),
            _ => project
                .materialization(name)
                .map_or("table", |x| x.as_str())
                .to_string(),
        };
        let mut config = model.config.clone();
        config.insert("enabled".into(), true.into());
        config.insert("materialized".into(), materialized.clone().into());
        let tags = config
            .get("tags")
            .map(crate::project_config::tag_list)
            .unwrap_or_default();
        config.insert("tags".into(), json!(tags));
        let mut columns = Map::new();
        for c in node.map(|n| n.columns.as_slice()).unwrap_or_default() {
            columns.insert(
                c.name.clone(),
                json!({"name": c.name, "description": "", "data_type": c.ty,
                       "meta": {}, "tags": [], "constraints": []}),
            );
        }
        let (node_package, in_package) = project.package_of(&model.path);
        // Relative to its project's (or package's) folder.
        let mut original = in_package.to_string_lossy().replace('\\', "/");
        // Relative to its model (or snapshot) path.
        let mut path = original
            .split_once('/')
            .map_or(original.clone(), |(_, rest)| rest.to_string());
        // Declared in a property file (a generic test, a snapshot with a
        // `relation`): castql names it `<file>/<name>.sql`.
        if let Some(file) = Path::new(&original)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
        {
            if file.ends_with(".yml") || file.ends_with(".yaml") {
                original = file;
                path = format!("{name}.sql");
            }
        }
        let mut n = json!({
            "database": database,
            "schema": schema,
            "name": name,
            "resource_type": kind(name),
            "package_name": node_package,
            "path": path,
            "original_file_path": original,
            "unique_id": uid,
            "fqn": model.fqn,
            "alias": name,
            "checksum": {"name": "sha256", "checksum": crate::hash::sha256_hex(raw.as_bytes())},
            "config": config,
            "tags": tags,
            "description": "",
            "columns": columns,
            "meta": model.config.get("meta").cloned().unwrap_or(json!({})),
            "group": null,
            "docs": {"show": true, "node_color": null},
            "patch_path": null,
            "build_path": null,
            "unrendered_config": {},
            "created_at": 0.0,
            "relation_name": if project.is_inlined(name) && materialized == "ephemeral" {
                Value::Null
            } else {
                Value::from(relation(name))
            },
            "raw_code": raw,
            "language": "sql",
            "refs": refs,
            "sources": source_pairs,
            "metrics": [],
            "depends_on": {"macros": [], "nodes": depends},
            "compiled_path": null,
            "compiled": compiled.contains_key(name),
            "compiled_code": compiled.get(name),
            "extra_ctes_injected": true,
            "extra_ctes": [],
            "contract": {"enforced": false, "alias_types": true, "checksum": null},
        });
        if let Some(t) = &model.test {
            // Tests are attached to models only (not to sources).
            let attached = (t.attached.as_ref())
                .filter(|a| project.models.contains_key(*a))
                .map(|a| model_id(a));
            n["column_name"] = json!(t.column);
            n["attached_node"] = json!(attached);
            // A test's failures are not stored in the database.
            n["relation_name"] = Value::Null;
            if t.test_name != "singular" {
                // Long names are shortened in the path: the start of
                // `<test>_<what it tests>`, then a hash of the name.
                if name.len() >= 64 {
                    let test = match &t.package {
                        Some(p) => format!("{p}_{}", t.test_name),
                        None => t.test_name.clone(),
                    };
                    let id = match t.attached.as_deref().map(|a| (a, a.split_once('.'))) {
                        Some((a, Some((s, tb)))) if !project.models.contains_key(a) => {
                            format!("source_{test}_{s}_{tb}")
                        }
                        Some((a, _)) => format!("{test}_{a}"),
                        None => test,
                    };
                    let short: String = id.chars().take(30).collect();
                    n["path"] = json!(format!(
                        "{short}_{}.sql",
                        crate::hash::md5_hex(name.as_bytes())
                    ));
                }
                let mut kwargs = t.args.clone();
                if let Some(c) = &t.column {
                    kwargs.insert("column_name".into(), c.clone().into());
                }
                if let Some(a) = &t.attached {
                    let target = match a.split_once('.') {
                        Some((s, tb)) if !project.models.contains_key(a) => {
                            format!("source('{s}', '{tb}')")
                        }
                        _ => format!("ref('{a}')"),
                    };
                    kwargs.insert(
                        "model".into(),
                        format!("{{{{ get_where_subquery({target}) }}}}").into(),
                    );
                }
                n["test_metadata"] =
                    json!({"name": t.test_name, "kwargs": kwargs, "namespace": t.package});
            }
        }
        nodes.insert(uid, n);
    }
    for (name, path) in &project.seeds {
        let uid = seed_id(name);
        let (seed_package, in_package) = project.package_of(path);
        let original = in_package.to_string_lossy().replace('\\', "/");
        let bytes = std::fs::read(project.root.join(path)).unwrap_or_default();
        parents.insert(uid.clone(), vec![]);
        nodes.insert(
            uid.clone(),
            json!({
                "database": database,
                "schema": schema,
                "name": name,
                "resource_type": "seed",
                "package_name": seed_package,
                "path": original.rsplit('/').next().unwrap_or(&original),
                "original_file_path": original,
                "unique_id": uid,
                "fqn": [seed_package, name],
                "alias": name,
                "checksum": {"name": "sha256", "checksum": crate::hash::sha256_hex(&bytes)},
                "config": {"enabled": true, "materialized": "seed", "tags": []},
                "tags": [],
                "description": "",
                "columns": {},
                "meta": {},
                "relation_name": relation(name),
                "raw_code": "",
                "root_path": project.root.to_string_lossy(),
                "depends_on": {"macros": []},
            }),
        );
    }
    let mut source_nodes = Map::new();
    for ((s, t), table) in sources.iter() {
        let uid = source_id(s, t);
        let (source_pkg, in_package) = project.package_of(Path::new(&table.file));
        let file = in_package.to_string_lossy().replace('\\', "/");
        parents.insert(uid.clone(), vec![]);
        source_nodes.insert(
            uid.clone(),
            json!({
                "database": table.database.clone().unwrap_or_else(|| database.clone()),
                "schema": table.schema,
                "name": t,
                "resource_type": "source",
                "package_name": source_pkg,
                "path": file,
                "original_file_path": file,
                "unique_id": uid,
                "fqn": std::iter::once(source_pkg)
                    .chain(table.dirs.iter().map(String::as_str))
                    .chain([s.as_str(), t.as_str()])
                    .collect::<Vec<_>>(),
                "source_name": s,
                "source_description": "",
                "loader": "",
                "identifier": table.identifier,
                "quoting": {},
                "loaded_at_field": null,
                "freshness": null,
                "external": table.external_location.as_ref().map(|l| json!({"location": l})),
                "description": "",
                "columns": {},
                "meta": {},
                "source_meta": {},
                "tags": [],
                "config": {"enabled": true},
                "relation_name": table.relation(&project.target).0,
                "created_at": 0.0,
            }),
        );
    }
    let mut children: BTreeMap<String, Vec<String>> =
        parents.keys().map(|k| (k.clone(), vec![])).collect();
    for (child, ps) in &parents {
        for p in ps {
            children.entry(p.clone()).or_default().push(child.clone());
        }
    }
    for c in children.values_mut() {
        c.sort();
    }
    let generated_at = {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        crate::manifest::utc_timestamp(now.as_secs())
    };
    let doc = json!({
        "metadata": {
            "dbt_schema_version": "https://schemas.getdbt.com/dbt/manifest/v12.json",
            "dbt_version": "1.9.0",
            "generated_at": generated_at,
            "invocation_id": invocation_id,
            "env": {},
            "project_name": pkg,
            "project_id": crate::hash::md5_hex(pkg.as_bytes()),
            "user_id": null,
            "send_anonymous_usage_stats": false,
            "adapter_type": "duckdb",
            "castql": true,
        },
        "nodes": nodes,
        "sources": source_nodes,
        "macros": {},
        "docs": {},
        "exposures": {},
        "metrics": {},
        "groups": {},
        "selectors": {},
        "disabled": {},
        "parent_map": parents,
        "child_map": children,
        "group_map": {},
        "saved_queries": {},
        "semantic_models": {},
        "unit_tests": {},
    });
    let path = project.root.join(PATH);
    let text = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?;
    std::fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))
}
