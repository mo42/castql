//! The dependency graph: ordering, waves and dbt-style node selection.
//! Used by both the compiler and the executor; depends on nothing else.

use std::collections::{BTreeMap, BTreeSet, HashMap};

/// Topological sort (dependencies first) with cycle detection. Output order is
/// deterministic: among independent nodes, alphabetical.
pub fn topo_sort(deps: &BTreeMap<&str, Vec<&str>>) -> Result<Vec<String>, String> {
    #[derive(Clone, Copy, PartialEq)]
    enum Mark {
        Visiting,
        Done,
    }
    fn visit<'a>(
        n: &'a str,
        deps: &BTreeMap<&'a str, Vec<&'a str>>,
        marks: &mut HashMap<&'a str, Mark>,
        path: &mut Vec<&'a str>,
        out: &mut Vec<String>,
    ) -> Result<(), String> {
        match marks.get(n) {
            Some(Mark::Done) => return Ok(()),
            Some(Mark::Visiting) => {
                let start = path.iter().position(|p| *p == n).unwrap();
                let mut cycle: Vec<&str> = path[start..].to_vec();
                cycle.push(n);
                return Err(format!("dependency cycle detected: {}", cycle.join(" -> ")));
            }
            None => {}
        }
        marks.insert(n, Mark::Visiting);
        path.push(n);
        let mut ds = deps.get(n).cloned().unwrap_or_default();
        ds.sort();
        for d in ds {
            visit(d, deps, marks, path, out)?;
        }
        path.pop();
        marks.insert(n, Mark::Done);
        out.push(n.to_string());
        Ok(())
    }
    let mut marks = HashMap::new();
    let mut out = vec![];
    for n in deps.keys() {
        visit(n, deps, &mut marks, &mut vec![], &mut out)?;
    }
    Ok(out)
}

/// Groups an execution order into waves: the nodes of a wave depend only on
/// nodes of earlier waves (or on nodes outside `order`), so they can run in
/// parallel.
pub fn waves(order: &[String], deps: &BTreeMap<&str, Vec<&str>>) -> Vec<Vec<String>> {
    let mut level: HashMap<&str, usize> = HashMap::new();
    let mut out: Vec<Vec<String>> = vec![];
    for n in order {
        let l = deps
            .get(n.as_str())
            .into_iter()
            .flatten()
            .filter_map(|d| level.get(d))
            .map(|l| l + 1)
            .max()
            .unwrap_or(0);
        level.insert(n, l);
        if out.len() <= l {
            out.resize(l + 1, vec![]);
        }
        out[l].push(n.clone());
    }
    out
}

/// One selector, in dbt's syntax: `name`, `+name` (with its ancestors),
/// `name+` (with its descendants), `2+name` / `name+1` (to a depth). A
/// name may be given as the path of its `.sql` file.
struct Selector {
    name: String,
    up: Option<usize>,
    down: Option<usize>,
}

fn parse_selector(s: &str) -> Result<Selector, String> {
    let bad = || format!("invalid selector `{s}`");
    let mut rest = s;
    let mut up = None;
    if let Some(i) = rest.find(|c: char| c != '+' && !c.is_ascii_digit()) {
        let (pre, r) = rest.split_at(i);
        if let Some(depth) = pre.strip_suffix('+') {
            up = Some(if depth.is_empty() {
                usize::MAX
            } else {
                depth.parse().map_err(|_| bad())?
            });
            rest = r;
        }
    }
    let mut down = None;
    if let Some(i) = rest.rfind(|c: char| c != '+' && !c.is_ascii_digit()) {
        let (r, post) = rest.split_at(i + 1);
        if let Some(depth) = post.strip_prefix('+') {
            down = Some(if depth.is_empty() {
                usize::MAX
            } else {
                depth.parse().map_err(|_| bad())?
            });
            rest = r;
        }
    }
    if rest.is_empty() {
        return Err(bad());
    }
    let name = if rest.ends_with(".sql") {
        std::path::Path::new(rest)
            .file_stem()
            .map_or(rest.to_string(), |s| s.to_string_lossy().to_string())
    } else {
        rest.to_string()
    };
    Ok(Selector { name, up, down })
}

/// Nodes within `depth` steps of `start` along `edges`.
fn reach<'a>(
    start: &'a str,
    edges: &BTreeMap<&'a str, Vec<&'a str>>,
    depth: usize,
    out: &mut BTreeSet<String>,
) {
    let mut frontier = vec![start];
    for _ in 0..depth {
        let mut next = vec![];
        for n in frontier {
            for &m in edges.get(n).into_iter().flatten() {
                if out.insert(m.to_string()) {
                    next.push(m);
                }
            }
        }
        if next.is_empty() {
            break;
        }
        frontier = next;
    }
}

/// The nodes selected by `select` (all when empty) minus those selected by
/// `exclude`, as in dbt: selecting a node does not select its upstream.
/// Names match exactly, else case-insensitively.
pub fn select(
    deps: &BTreeMap<&str, Vec<&str>>,
    select: &[String],
    exclude: &[String],
) -> Result<BTreeSet<String>, String> {
    let mut children: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (&n, ds) in deps {
        for &d in ds {
            children.entry(d).or_default().push(n);
        }
    }
    let find = |name: &str| -> Result<&str, String> {
        deps.get_key_value(name)
            .map(|(k, _)| *k)
            .or_else(|| deps.keys().find(|k| k.eq_ignore_ascii_case(name)).copied())
            .ok_or_else(|| format!("no node matches selector `{name}`"))
    };
    let expand = |sels: &[String]| -> Result<BTreeSet<String>, String> {
        let mut out = BTreeSet::new();
        for s in sels {
            let sel = parse_selector(s)?;
            let n = find(&sel.name)?;
            out.insert(n.to_string());
            if let Some(d) = sel.up {
                reach(n, deps, d, &mut out);
            }
            if let Some(d) = sel.down {
                reach(n, &children, d, &mut out);
            }
        }
        Ok(out)
    };
    let mut chosen = if select.is_empty() {
        deps.keys().map(|k| k.to_string()).collect()
    } else {
        expand(select)?
    };
    for n in expand(exclude)? {
        chosen.remove(&n);
    }
    Ok(chosen)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph<'a>(edges: &[(&'a str, &[&'a str])]) -> BTreeMap<&'a str, Vec<&'a str>> {
        edges.iter().map(|(n, d)| (*n, d.to_vec())).collect()
    }

    fn sel(g: &BTreeMap<&str, Vec<&str>>, s: &[&str], x: &[&str]) -> Vec<String> {
        let s: Vec<String> = s.iter().map(|s| s.to_string()).collect();
        let x: Vec<String> = x.iter().map(|s| s.to_string()).collect();
        select(g, &s, &x).unwrap().into_iter().collect()
    }

    #[test]
    fn selects_like_dbt() {
        // a -> b -> c -> d
        let g = graph(&[("a", &[]), ("b", &["a"]), ("c", &["b"]), ("d", &["c"])]);
        assert_eq!(sel(&g, &["c"], &[]), vec!["c"]);
        assert_eq!(sel(&g, &["+c"], &[]), vec!["a", "b", "c"]);
        assert_eq!(sel(&g, &["b+"], &[]), vec!["b", "c", "d"]);
        assert_eq!(sel(&g, &["1+c+1"], &[]), vec!["b", "c", "d"]);
        assert_eq!(sel(&g, &["queries/C.sql"], &[]), vec!["c"]);
        assert_eq!(sel(&g, &[], &["b+"]), vec!["a"]);
        assert!(select(&g, &["zz".into()], &[]).is_err());
        assert!(select(&g, &["+".into()], &[]).is_err());
    }

    #[test]
    fn waves_group_independent_nodes() {
        let g = graph(&[("a", &[]), ("b", &["a"]), ("c", &[]), ("d", &["b", "c"])]);
        let order = topo_sort(&g).unwrap();
        assert_eq!(
            waves(&order, &g),
            vec![vec!["a", "c"], vec!["b"], vec!["d"]]
        );
    }
}
