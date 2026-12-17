//! The node selection syntax (`-s`, `--exclude`), over the manifest.
//!
//! - Arguments are unions; within one, space-separated items are unions too,
//!   and comma-separated parts intersect: `-s "tag:a,staging other"`.
//! - Graph operators: `+x` (ancestors), `x+` (descendants), `2+x+1` (to a
//!   depth), `@x` (descendants and all their ancestors).
//! - Methods: `fqn:` (the default: a name, or a folder path with dots, as
//!   `staging.orders`), `path:` (the default for values with `/`), `file:`
//!   (the default for `name.sql`), `tag:`, `config.<key>:`, `package:`,
//!   `resource_type:`, `source:` (the nodes reading a source, with `+`).
//!   Values may contain `*` and `?` wildcards.

use crate::manifest::{Manifest, Node, NodeKind};
use serde_json::Value as Json;
use std::collections::{BTreeMap, BTreeSet};

/// Shell-style wildcards: `*` (any run of characters), `?` (one).
fn glob(pat: &str, s: &str) -> bool {
    let (p, t): (Vec<char>, Vec<char>) = (pat.chars().collect(), s.chars().collect());
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

struct Atom {
    method: String,
    value: String,
    up: Option<usize>,
    down: Option<usize>,
    at: bool,
}

fn depth(s: &str, whole: &str) -> Result<usize, String> {
    if s.is_empty() {
        Ok(usize::MAX)
    } else {
        s.parse().map_err(|_| format!("invalid selector `{whole}`"))
    }
}

fn parse_atom(s: &str) -> Result<Atom, String> {
    let bad = || format!("invalid selector `{s}`");
    let mut rest = s;
    let at = rest.starts_with('@');
    if at {
        rest = &rest[1..];
    }
    let mut up = None;
    if !at {
        let digits = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        if rest[digits..].starts_with('+') {
            up = Some(depth(&rest[..digits], s)?);
            rest = &rest[digits + 1..];
        }
    }
    let mut down = None;
    let trailing = rest.len() - rest.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    let before = &rest[..rest.len() - trailing];
    if let Some(r) = before.strip_suffix('+') {
        down = Some(depth(&rest[rest.len() - trailing..], s)?);
        rest = r;
    }
    if rest.is_empty() {
        return Err(bad());
    }
    let (method, value) = match rest.split_once(':') {
        Some((m, v)) => (m.to_string(), v.to_string()),
        None if rest.contains('/') => ("path".to_string(), rest.to_string()),
        None if rest.ends_with(".sql") => ("file".to_string(), rest.to_string()),
        None => ("fqn".to_string(), rest.to_string()),
    };
    if value.is_empty() {
        return Err(bad());
    }
    Ok(Atom {
        method,
        value,
        up,
        down,
        at,
    })
}

fn config_matches(v: &Json, pat: &str) -> bool {
    match v {
        Json::String(s) => glob(pat, s),
        Json::Bool(b) => pat.eq_ignore_ascii_case(&b.to_string()),
        Json::Number(n) => pat == n.to_string(),
        Json::Array(a) => a.iter().any(|x| config_matches(x, pat)),
        _ => false,
    }
}

/// Whether `parts` match the start of `fqn`, part by part.
fn prefix(parts: &[&str], fqn: &[String]) -> bool {
    parts.len() <= fqn.len() && parts.iter().zip(fqn).all(|(p, f)| glob(p, f))
}

/// Whether a node matches a method and value (`source:` is handled apart).
fn matches(name: &str, node: &Node, method: &str, value: &str) -> Result<bool, String> {
    Ok(match method {
        "fqn" => {
            let parts: Vec<&str> = value.split('.').collect();
            (parts.len() == 1 && glob(parts[0], name))
                || prefix(&parts, &node.fqn)
                || (!node.fqn.is_empty() && prefix(&parts, &node.fqn[1..]))
        }
        "path" => {
            let v = value.trim_start_matches("./").trim_end_matches('/');
            node.path == v || node.path.starts_with(&format!("{v}/")) || glob(v, &node.path)
        }
        "file" => {
            let file = node.path.rsplit('/').next().unwrap_or(&node.path);
            glob(value, file) || glob(value, file.trim_end_matches(".sql"))
        }
        "tag" => node.tags.iter().any(|t| glob(value, t)),
        "package" => node.fqn.first().is_some_and(|p| glob(value, p)),
        "resource_type" => match node.kind {
            NodeKind::Model => glob(value, "model"),
            NodeKind::Test => glob(value, "test"),
            NodeKind::Snapshot => glob(value, "snapshot"),
        },
        "test_name" => node
            .test
            .as_ref()
            .is_some_and(|t| glob(value, &t.test_name)),
        "test_type" => node.test.as_ref().is_some_and(|t| {
            let ty = if t.test_name == "singular" {
                "singular"
            } else {
                "generic"
            };
            glob(value, ty)
        }),
        m if m.starts_with("config.") => node
            .config
            .get(&m["config.".len()..])
            .is_some_and(|v| config_matches(v, value)),
        _ => return Err(format!("unknown selector method `{method}:`")),
    })
}

/// Nodes within `depth` steps of `start` along `edges`.
fn reach(start: &str, edges: &BTreeMap<&str, Vec<&str>>, depth: usize, out: &mut BTreeSet<String>) {
    let mut frontier = vec![start.to_string()];
    for _ in 0..depth {
        let mut next = vec![];
        for n in frontier {
            for &m in edges.get(n.as_str()).into_iter().flatten() {
                if out.insert(m.to_string()) {
                    next.push(m.to_string());
                }
            }
        }
        if next.is_empty() {
            break;
        }
        frontier = next;
    }
}

struct Graph<'a> {
    m: &'a Manifest,
    parents: BTreeMap<&'a str, Vec<&'a str>>,
    children: BTreeMap<&'a str, Vec<&'a str>>,
}

impl Graph<'_> {
    fn atom(&self, a: &Atom) -> Result<BTreeSet<String>, String> {
        let mut out = BTreeSet::new();
        if a.method == "source" {
            // Sources are not nodes: `source:x+` selects their readers and
            // what is downstream of them.
            let readers = self.m.nodes.iter().filter(|(_, n)| {
                n.sources.iter().any(|s| {
                    let (src, table) = s.split_once('.').unwrap_or((s, ""));
                    glob(&a.value, s) || glob(&a.value, src) || glob(&a.value, table)
                })
            });
            if let Some(d) = a.down {
                for (name, _) in readers {
                    out.insert(name.clone());
                    reach(name, &self.children, d.saturating_sub(1), &mut out);
                }
            }
            return Ok(out);
        }
        for (name, node) in &self.m.nodes {
            if !matches(name, node, &a.method, &a.value)? {
                continue;
            }
            out.insert(name.clone());
            if a.at {
                let mut down = BTreeSet::new();
                reach(name, &self.children, usize::MAX, &mut down);
                down.insert(name.clone());
                for d in &down {
                    reach(d, &self.parents, usize::MAX, &mut out);
                }
                out.extend(down);
            }
            if let Some(d) = a.up {
                reach(name, &self.parents, d, &mut out);
            }
            if let Some(d) = a.down {
                reach(name, &self.children, d, &mut out);
            }
        }
        Ok(out)
    }

    /// One argument: space-separated unions of comma-separated intersections.
    fn arg(&self, s: &str) -> Result<BTreeSet<String>, String> {
        let mut out = BTreeSet::new();
        for item in s.split_whitespace() {
            let mut set: Option<BTreeSet<String>> = None;
            for part in item.split(',').filter(|p| !p.is_empty()) {
                let found = self.atom(&parse_atom(part)?)?;
                set = Some(match set {
                    None => found,
                    Some(s) => s.intersection(&found).cloned().collect(),
                });
            }
            let set = set.unwrap_or_default();
            if set.is_empty() {
                eprintln!("warning: the selection criterion `{item}` does not match any node");
            }
            out.extend(set);
        }
        Ok(out)
    }
}

/// The nodes selected by `select` (all when empty) minus those `exclude`
/// selects. Selecting a node does not select its upstream.
pub fn select(
    m: &Manifest,
    select: &[String],
    exclude: &[String],
) -> Result<BTreeSet<String>, String> {
    let parents = m.deps();
    let mut children: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (&n, ds) in &parents {
        for &d in ds {
            children.entry(d).or_default().push(n);
        }
    }
    let g = Graph {
        m,
        parents,
        children,
    };
    let mut chosen = BTreeSet::new();
    if select.is_empty() {
        chosen.extend(m.nodes.keys().cloned());
    }
    for s in select {
        chosen.extend(g.arg(s)?);
    }
    for x in exclude {
        for n in g.arg(x)? {
            chosen.remove(&n);
        }
    }
    Ok(chosen)
}

/// The nodes any of `args` selects (none when empty).
pub fn matching(m: &Manifest, args: &[String]) -> Result<BTreeSet<String>, String> {
    if args.is_empty() {
        return Ok(BTreeSet::new());
    }
    let all = select(m, &[], &[])?;
    let rest = select(m, &[], args)?;
    Ok(all.difference(&rest).cloned().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(path: &str, deps: &[&str], tags: &[&str], config: Json) -> Node {
        let name = path.rsplit('/').next().unwrap().trim_end_matches(".sql");
        let mut fqn = vec!["shop".to_string()];
        let parts: Vec<&str> = path.split('/').collect();
        fqn.extend(parts[1..parts.len() - 1].iter().map(|s| s.to_string()));
        fqn.push(name.to_string());
        Node {
            kind: NodeKind::Model,
            path: path.into(),
            fqn,
            tags: tags.iter().map(|s| s.to_string()).collect(),
            deps: deps.iter().map(|s| s.to_string()).collect(),
            sources: if name == "stg_orders" {
                vec!["raw.orders".into()]
            } else {
                vec![]
            },
            bin: None,
            bin_incremental: None,
            materialized: "table".into(),
            inlined: false,
            compile_at_run: false,
            deferred: None,
            format: None,
            output: None,
            writes: vec![],
            columns: vec![],
            config: match config {
                Json::Object(m) => m,
                _ => Default::default(),
            },
            test: None,
            error: None,
            skipped: None,
        }
    }

    fn manifest() -> Manifest {
        // stg_orders -> orders -> revenue; stg_customers -> customers -> revenue
        let mut m = Manifest::new();
        let n = &mut m.nodes;
        n.insert(
            "stg_orders".into(),
            node(
                "models/staging/stg_orders.sql",
                &[],
                &["stg"],
                serde_json::json!({}),
            ),
        );
        n.insert(
            "stg_customers".into(),
            node(
                "models/staging/stg_customers.sql",
                &[],
                &["stg", "pii"],
                serde_json::json!({}),
            ),
        );
        n.insert(
            "orders".into(),
            node(
                "models/marts/orders.sql",
                &["stg_orders"],
                &[],
                serde_json::json!({"materialized": "table"}),
            ),
        );
        n.insert(
            "customers".into(),
            node(
                "models/marts/customers.sql",
                &["stg_customers"],
                &["pii"],
                serde_json::json!({"materialized": "view"}),
            ),
        );
        n.insert(
            "revenue".into(),
            node(
                "models/marts/revenue.sql",
                &["orders", "customers"],
                &[],
                serde_json::json!({}),
            ),
        );
        m
    }

    fn sel(s: &[&str], x: &[&str]) -> Vec<String> {
        let m = manifest();
        let s: Vec<String> = s.iter().map(|s| s.to_string()).collect();
        let x: Vec<String> = x.iter().map(|s| s.to_string()).collect();
        select(&m, &s, &x).unwrap().into_iter().collect()
    }

    #[test]
    fn methods() {
        assert_eq!(sel(&["orders"], &[]), vec!["orders"]);
        assert_eq!(sel(&["staging"], &[]), vec!["stg_customers", "stg_orders"]);
        assert_eq!(sel(&["shop.marts.rev*"], &[]), vec!["revenue"]);
        assert_eq!(
            sel(&["models/staging"], &[]),
            vec!["stg_customers", "stg_orders"]
        );
        assert_eq!(sel(&["path:models/marts/orders.sql"], &[]), vec!["orders"]);
        assert_eq!(sel(&["orders.sql"], &[]), vec!["orders"]);
        assert_eq!(sel(&["tag:pii"], &[]), vec!["customers", "stg_customers"]);
        assert_eq!(sel(&["config.materialized:table"], &[]), vec!["orders"]);
        assert_eq!(sel(&["package:shop"], &[]).len(), 5);
        assert_eq!(
            sel(&["source:raw.orders+"], &[]),
            vec!["orders", "revenue", "stg_orders"]
        );
        assert!(sel(&["source:raw"], &[]).is_empty());
    }

    #[test]
    fn operators_and_sets() {
        assert_eq!(sel(&["+orders"], &[]), vec!["orders", "stg_orders"]);
        assert_eq!(sel(&["stg_orders+1"], &[]), vec!["orders", "stg_orders"]);
        assert_eq!(
            sel(&["1+revenue"], &[]),
            vec!["customers", "orders", "revenue"]
        );
        assert_eq!(
            sel(&["@stg_orders"], &[]),
            vec![
                "customers",
                "orders",
                "revenue",
                "stg_customers",
                "stg_orders"
            ]
        );
        assert_eq!(sel(&["tag:pii,staging"], &[]), vec!["stg_customers"]);
        assert_eq!(sel(&["orders customers"], &[]), vec!["customers", "orders"]);
        assert_eq!(
            sel(&["staging+"], &["tag:pii"]),
            vec!["orders", "revenue", "stg_orders"]
        );
        assert_eq!(sel(&[], &["marts"]), vec!["stg_customers", "stg_orders"]);
        let m = manifest();
        assert!(select(&m, &["bogus:x".into()], &[]).is_err());
        assert!(select(&m, &["+".into()], &[]).is_err());
    }

    #[test]
    fn globs() {
        assert!(glob("stg_*", "stg_orders"));
        assert!(glob("*", ""));
        assert!(glob("a?c*", "abcdef"));
        assert!(!glob("stg_*", "orders"));
        assert!(!glob("a*b", "acbx"));
    }
}
